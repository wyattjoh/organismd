//! `storageCredentials`: in `prefix` mode each App's Nodes hold MinIO
//! credentials confined to its own Prefix, proved before they're used,
//! kept across restarts and revoked with the App; `shared` keeps
//! organismd's own, and a switch from it moves every App onto its own.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, KeyAccess, TestBucket, counter, free_blocks, greeter,
    process_environ, wait_until,
};
use serde_json::{Value, json};

fn prefix_mode() -> Option<Value> {
    Some(json!({ "mode": "prefix", "backend": "minio" }))
}

/// A secrets identity, which `prefix` mode encrypts issued credentials to.
fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string()
}

/// The bucket credentials the App's Node runs with, and the whole
/// environment they came from.
fn node_key(daemon: &Daemon, app: &str) -> (String, String, Vec<String>) {
    let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{view}");
    let pid = view["nodes"][0]["pid"]
        .as_u64()
        .expect("the App has a Node") as u32;
    let environ = process_environ(pid).expect("read the Node's environment");
    let read = |name: &str| {
        let prefix = format!("{name}=");
        environ
            .iter()
            .find_map(|entry| entry.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("the Node's environment has no {name}"))
            .to_string()
    };
    let (access, secret) = (read("AWS_ACCESS_KEY_ID"), read("AWS_SECRET_ACCESS_KEY"));
    (access, secret, environ)
}

fn daemon(harness: &Harness, bucket: &TestBucket, storage: Option<Value>) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            storage_credentials: storage,
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    )
}

#[test]
fn each_apps_node_holds_a_key_that_reaches_only_its_own_prefix() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.commit_artifact("shop-2", greeter("howdy"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));

    let (access, secret, environ) = node_key(&daemon, "shop");
    let (other, _, other_environ) = node_key(&daemon, "shop-2");
    assert_ne!(access, other);
    for entry in environ.iter().chain(&other_environ) {
        assert!(
            !entry.contains(&harness.minio.access_key)
                && !entry.contains(&harness.minio.secret_key),
            "a Node holds organismd's own credentials: {entry}"
        );
    }

    let allows = |what, key: &str| bucket.allows(&access, &secret, what, key);
    // Its own Prefix: what celld wrote there, and anything new.
    assert!(allows(KeyAccess::Read, "shop/deploy/current.json"));
    assert!(allows(KeyAccess::Write, "shop/written-by-its-key"));
    assert!(allows(KeyAccess::List, "shop"));
    // Another App's Prefix and organismd's own state.
    for (what, key) in [
        (KeyAccess::Read, "shop-2/deploy/current.json"),
        (KeyAccess::Write, "shop-2/deploy/current.json"),
        (KeyAccess::Delete, "shop-2/deploy/current.json"),
        (KeyAccess::List, "shop-2"),
        (KeyAccess::Read, "_organism/lease.json"),
        (KeyAccess::Write, "_organism/lease.json"),
        (KeyAccess::List, "_organism"),
    ] {
        assert!(!allows(what, key), "App shop's key may {what:?} {key}");
    }
    assert!(bucket.get("shop-2/deploy/current.json").is_some());

    // The policy names the App's Prefix and nothing more.
    let users = bucket.scoped_users();
    let (_, granted) = users
        .iter()
        .find(|(user, _)| user == &access)
        .unwrap_or_else(|| panic!("App shop's Node holds an unknown key: {users:?}"));
    assert_eq!(
        granted,
        &[
            format!("arn:aws:s3:::{}/shop/*", bucket.name),
            format!("arn:aws:s3:::{}", bucket.name),
        ]
    );

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let left: Vec<_> = (bucket.scoped_users().into_iter())
        .map(|(user, _)| user)
        .collect();
    assert_eq!(left, [other], "the deleted App's key is revoked");
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));
}

#[test]
fn a_deleted_apps_key_is_revoked_once_the_store_answers_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");
    assert_eq!(bucket.keys("_organism/secrets/shop").len(), 1);

    // MinIO's admin API can't remove the App's user: the delete fails after
    // the Prefix is gone, and its cleanup retries.
    proxy.refuse_matching(Some("/minio/admin/v3/remove-user"));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("revoke App shop's storage credentials")),
        "{body}"
    );
    assert!(
        bucket.keys("shop").is_empty(),
        "the Prefix is deleted first"
    );
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(view["storageCredentials"]["state"], "revoking", "{view}");
    assert!(
        view["storageCredentials"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("revoke App shop's storage credentials")),
        "{view}"
    );
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/still-here"));

    proxy.refuse_matching(None);
    wait_until("the delete's retry", Duration::from_secs(60), || {
        let (status, _) = daemon.request("GET", "/apps/shop", None);
        (status == 404).then_some(())
    });
    assert!(!bucket.allows(&access, &secret, KeyAccess::Write, "shop/after-delete"));
    assert!(bucket.scoped_users().is_empty(), "the key is revoked");
    assert_eq!(
        bucket.keys("_organism/secrets/shop"),
        Vec::<String>::new(),
        "no stored key remains"
    );
}

#[test]
fn a_rotation_rolls_the_app_onto_a_new_key_and_revokes_the_old() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");

    let output = daemon.organismctl(&["app", "rotate-storage-credentials", "shop", "--json"]);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        daemon.logs()
    );
    let view: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(view["nodes"][0]["generation"], 1, "{view}");
    let (rotated, rotated_secret, _) = node_key(&daemon, "shop");
    assert_ne!(rotated_secret, secret);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert!(bucket.allows(
        &rotated,
        &rotated_secret,
        KeyAccess::Read,
        "shop/deploy/current.json"
    ));
    assert!(!bucket.allows(
        &access,
        &secret,
        KeyAccess::Read,
        "shop/deploy/current.json"
    ));
    let users: Vec<_> = (bucket.scoped_users().into_iter())
        .map(|(user, _)| user)
        .collect();
    assert_eq!(users, [rotated], "only the new key is left");

    // A Commit, and a restarted daemon, run on the new key.
    daemon.commit_artifact("shop", greeter("hello again"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello again".into()));
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    wait_until("the restored App to serve", Duration::from_secs(60), || {
        Some(daemon.app_get("shop", "/")).filter(|(status, _)| *status == 200)
    });
    assert_eq!(node_key(&daemon, "shop").1, rotated_secret);
}

#[test]
fn a_rotation_whose_roll_fails_leaves_the_app_on_its_old_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let port = free_blocks(1);
    // Something else holds the block's slot B, which the Roll's Node needs.
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", port + 2)).unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            port_range: Some((port, port + 3)),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");

    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("Roll to Node 1 failed")),
        "{body}"
    );
    assert_eq!(node_key(&daemon, "shop").1, secret);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert!(bucket.allows(&access, &secret, KeyAccess::Write, "shop/after-the-roll"));
    let users: Vec<_> = (bucket.scoped_users().into_iter())
        .map(|(user, _)| user)
        .collect();
    assert_eq!(users, [access], "the new key is revoked");
    // A Commit still runs on the old key.
    daemon.commit_artifact("shop", greeter("hello again"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello again".into()));
}

/// The App's view, as `GET /apps/{name}` answers it.
fn view_of(daemon: &Daemon, app: &str) -> Value {
    let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{view}");
    view
}

#[test]
fn status_reports_the_mode_and_each_apps_credential_state_but_never_a_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    let (access, secret, _) = node_key(&daemon, "shop");

    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["storageCredentials"],
        json!({ "mode": "prefix", "backend": "minio" })
    );
    assert_eq!(
        body["apps"][0]["storageCredentials"],
        json!({ "state": "issued" })
    );
    let view = view_of(&daemon, "shop");
    assert_eq!(view["storageCredentials"], json!({ "state": "issued" }));

    let printed = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&printed.stdout).into_owned();
    assert!(
        printed.contains("Storage credentials: prefix (minio)"),
        "{printed}"
    );
    let shown = daemon.organismctl(&["app", "show", "shop"]);
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown
            .lines()
            .any(|line| line.starts_with("STORAGE CREDENTIALS") && line.ends_with("issued")),
        "{shown}"
    );
    for text in [body.to_string(), view.to_string(), printed, shown] {
        for key in [&access, &secret, &harness.minio.access_key] {
            assert!(!text.contains(key.as_str()), "{text}");
        }
    }
}

#[test]
fn shared_mode_has_no_key_to_rotate() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    daemon.create_app("shop");
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("shared")),
        "{body}"
    );
}

#[test]
fn a_commit_and_a_roll_run_on_the_apps_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");

    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(body["nodes"][0]["generation"], 1, "{body}");
    let (rolled_access, rolled_secret, environ) = node_key(&daemon, "shop");
    assert!(environ.iter().any(|entry| entry == "ROLLED=yes"));
    assert_eq!((rolled_access, rolled_secret), (access, secret));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));

    daemon.commit_artifact("shop", greeter("hello again"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello again".into()));
}

#[test]
fn a_restarted_daemon_reuses_the_stored_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config());
    let (_, body) = wait_until("the restored App to serve", Duration::from_secs(60), || {
        Some(daemon.app_get("shop", "/")).filter(|(status, _)| *status == 200)
    });
    assert_eq!(body, "hello");
    // Not issued again: a new issue would replace the secret.
    let (restored_access, restored_secret, _) = node_key(&daemon, "shop");
    assert_eq!((restored_access, restored_secret), (access, secret));
    assert_eq!(bucket.scoped_users().len(), 1);
}

/// The App's Node serves its restored Deployment.
fn wait_to_serve(daemon: &Daemon, app: &str, path: &str) -> String {
    let what = format!("App {app} to serve");
    let (_, body) = wait_until(&what, Duration::from_secs(60), || {
        Some(daemon.app_get(app, path)).filter(|(status, _)| *status == 200)
    });
    body
}

#[test]
fn switching_from_shared_to_prefix_moves_every_app_onto_its_own_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = |storage| DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: storage,
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config(Some(json!({ "mode": "shared" }))));
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", counter());
    daemon.commit_artifact("shop-2", greeter("howdy"));
    for expected in 1..=2 {
        assert_eq!(
            daemon.app_get("shop", "/?name=kept"),
            (200, expected.to_string())
        );
    }
    assert_eq!(node_key(&daemon, "shop").0, harness.minio.access_key);
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    // The Durable Object kept its count, and the Deployment is the same.
    assert_eq!(wait_to_serve(&daemon, "shop", "/?name=kept"), "3");
    assert_eq!(wait_to_serve(&daemon, "shop-2", "/"), "howdy");
    let users = bucket.scoped_users();
    assert_eq!(users.len(), 2, "{users:?}");
    for (app, other) in [("shop", "shop-2"), ("shop-2", "shop")] {
        let (access, secret, _) = node_key(&daemon, app);
        assert!(
            users.iter().any(|(user, _)| user == &access),
            "App {app}'s Node holds {access}, not an issued key"
        );
        let allows = |what, key: &str| bucket.allows(&access, &secret, what, key);
        assert!(allows(
            KeyAccess::Read,
            &format!("{app}/deploy/current.json")
        ));
        assert!(!allows(
            KeyAccess::Read,
            &format!("{other}/deploy/current.json")
        ));
        assert!(!allows(KeyAccess::Read, "_organism/lease.json"));
    }
}

#[test]
fn an_app_whose_key_fails_the_probe_on_the_switch_stays_on_shared_credentials() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let config = |storage| DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: storage,
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config(Some(json!({ "mode": "shared" }))));
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.commit_artifact("shop-2", greeter("howdy"));
    daemon.stop();

    // App shop's new key can't write its own Prefix.
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let daemon = harness.daemon_with(&bucket, config(prefix_mode()));
    assert_eq!(wait_to_serve(&daemon, "shop", "/"), "hello");
    assert_eq!(wait_to_serve(&daemon, "shop-2", "/"), "howdy");
    assert_eq!(node_key(&daemon, "shop").0, harness.minio.access_key);
    let (access, _, _) = node_key(&daemon, "shop-2");
    let users: Vec<_> = (bucket.scoped_users().into_iter())
        .map(|(user, _)| user)
        .collect();
    assert_eq!(users, [access], "App shop's failed key is revoked");
    assert!(
        daemon.logs().contains(
            "App shop stays on organismd's own storage credentials: App shop's credentials can't write inside its Prefix"
        ),
        "{}",
        daemon.logs()
    );

    // Status reports it as an error, and why.
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(view["storageCredentials"]["state"], "error", "{view}");
    assert!(
        view["storageCredentials"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("stays on organismd's own storage credentials")),
        "{view}"
    );
    assert_eq!(
        view_of(&daemon, "shop-2")["storageCredentials"],
        json!({ "state": "issued" })
    );
    let shown = daemon.organismctl(&["app", "show", "shop"]);
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown.contains("STORAGE CREDENTIALS") && shown.contains("stays on organismd's own"),
        "{shown}"
    );

    // It stays on them through a Roll.
    proxy.refuse_matching(None);
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(node_key(&daemon, "shop").0, harness.minio.access_key);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    // A rotation moves it onto a key of its own, and only stops using
    // organismd's, which keep working.
    let (status, body) = daemon.request("POST", "/apps/shop/storage-credentials/rotate", None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(
        body["storageCredentials"],
        json!({ "state": "issued" }),
        "{body}"
    );
    let (access, secret, _) = node_key(&daemon, "shop");
    assert_ne!(access, harness.minio.access_key);
    assert!(bucket.allows(
        &access,
        &secret,
        KeyAccess::Read,
        "shop/deploy/current.json"
    ));
    assert!(bucket.allows(
        &harness.minio.access_key,
        &harness.minio.secret_key,
        KeyAccess::Write,
        "_organism/still-organismds"
    ));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert_eq!(bucket.scoped_users().len(), 2);
}

#[test]
fn a_replacement_gets_a_key_of_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let (access, secret, _) = node_key(&daemon, "shop");

    // Alchemy's Replacement creates the App anew under another name.
    daemon.create_app("shop-next");
    let (replacement, _, _) = node_key(&daemon, "shop-next");
    assert_ne!(replacement, access);

    // An App deleted and created again under its name is a new incarnation,
    // which never gets the old one's key back.
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    daemon.create_app("shop");
    let (_, recreated, _) = node_key(&daemon, "shop");
    assert_ne!(recreated, secret);
    assert!(
        !bucket.allows(&access, &secret, KeyAccess::List, "shop"),
        "the deleted incarnation's key still works"
    );
}

#[test]
fn an_app_whose_key_fails_the_probe_is_not_created() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    // The App's own key can't write its own Prefix.
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().is_some_and(
            |error| error.contains("App shop's credentials can't write inside its Prefix")
        ),
        "{body}"
    );
    assert!(
        bucket.scoped_users().is_empty(),
        "the failed key is revoked"
    );
    let (status, _) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 404);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["apps"], json!([]), "{status}");

    proxy.refuse_matching(None);
    daemon.create_app("shop");
    assert_eq!(bucket.scoped_users().len(), 1);
}

#[test]
fn prefix_mode_needs_the_secrets_identity() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: prefix_mode(),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials.mode: prefix needs the secrets section"),
        "{stderr}"
    );
}

#[test]
fn a_fresh_install_with_storage_credentials_unset_is_refused_naming_the_choices() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // celld diagnose's requests fail, so a diagnosis that ran would warn.
    let proxy = harness.proxy();
    proxy.refuse_matching(Some("store-diagnose"));
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: None,
            secrets_identity: Some(identity()),
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials: unset on an Organism with no Apps yet"),
        "{stderr}"
    );
    for choice in [
        r#""prefix" with backend "minio", "aws" or "seaweedfs""#,
        r#""bucketPerApp" with backend "r2""#,
        r#""shared""#,
    ] {
        assert!(stderr.contains(choice), "{choice} in {stderr}");
    }
    // Refused before celld's storage test writes anything.
    assert!(!stderr.contains("celld diagnose"), "{stderr}");
}

#[test]
fn an_existing_install_with_storage_credentials_unset_keeps_shared_with_the_warning() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    first.create_app("shop");
    first.stop();

    let daemon = daemon(&harness, &bucket, None);
    wait_until("App shop to restore", Duration::from_secs(60), || {
        Some(()).filter(|()| view_of(&daemon, "shop")["nodes"][0]["pid"].is_u64())
    });
    assert_eq!(node_key(&daemon, "shop").0, harness.minio.access_key);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        status["storageCredentials"],
        json!({ "mode": "shared", "backend": null })
    );
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "shared" })
    );
    assert!(
        daemon
            .logs()
            .contains("every App's Nodes hold organismd's own bucket credentials"),
        "{}",
        daemon.logs()
    );
}

#[test]
fn shared_mode_hands_every_app_organismds_own_credentials() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, Some(json!({ "mode": "shared" })));
    daemon.create_app("shop");
    assert_eq!(node_key(&daemon, "shop").0, harness.minio.access_key);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        status["storageCredentials"],
        json!({ "mode": "shared", "backend": null })
    );
    assert_eq!(
        view_of(&daemon, "shop")["storageCredentials"],
        json!({ "state": "shared" })
    );
    // An explicit shared mode is a choice, so it isn't warned about.
    assert!(
        !daemon
            .logs()
            .contains("every App's Nodes hold organismd's own bucket credentials"),
        "{}",
        daemon.logs()
    );
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert!(bucket.scoped_users().is_empty());
}

/// A 0600 file holding `secret`, as `adminSecretKeyFile` and
/// `apiTokenFile` must be.
fn private_file(dir: &tempfile::TempDir, name: &str, secret: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.path().join(name);
    std::fs::write(&path, secret).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.display().to_string()
}

#[test]
fn an_admin_identity_without_admin_rights_is_refused_at_startup() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // It reaches every object, but not MinIO's admin API.
    let user = bucket.user_without_admin();
    let dir = tempfile::tempdir().unwrap();
    let secret = private_file(&dir, "admin-secret", &user.secret_key);
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            storage_credentials: Some(json!({
                "mode": "prefix",
                "backend": "minio",
                "adminAccessKeyId": user.access_key,
                "adminSecretKeyFile": secret,
            })),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("storageCredentials: the startup check failed to issue throwaway storage credentials on MinIO at http://"),
        "{stderr}"
    );
    assert!(bucket.scoped_users().is_empty());
}

#[test]
fn bucket_per_app_is_refused_at_startup_while_apps_keep_their_data_in_prefixes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let identity = identity();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            storage_credentials: prefix_mode(),
            secrets_identity: Some(identity.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.stop();

    // Refused before organismd ever calls Cloudflare.
    let dir = tempfile::tempdir().unwrap();
    let token = private_file(&dir, "cloudflare-token", "unused-token");
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            storage_credentials: Some(json!({
                "mode": "bucketPerApp",
                "backend": "r2",
                "accountId": "acct",
                "apiTokenFile": token,
            })),
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The Registry lists the Apps in no particular order.
    let refused = ["shop, shop-2", "shop-2, shop"].iter().any(|apps| {
        stderr.contains(&format!(
            "storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps {apps} keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet; keep mode \"prefix\" or \"shared\", or delete these Apps first"
        ))
    });
    assert!(refused, "{stderr}");
}
