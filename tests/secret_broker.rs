//! The secret broker: an App's secrets, age-encrypted in the bucket, handed
//! over loopback only to a bearer of one of that App's tokens.

mod harness;

use std::thread;
use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, Proxy, TestBucket};
use serde_json::{Value, json};

const API_KEY: &str = "sk-live-canary-7c1e9f";
const DATABASE_URL: &str = "postgres://canary:hunter2@db.internal/shop";

fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string()
}

fn brokered(harness: &Harness, bucket: &TestBucket, identity: &str) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            secrets_identity: Some(identity.to_string()),
            ..DaemonConfig::default()
        },
    )
}

/// How long a request is given to reach the stalled bucket.
const SETTLE: Duration = Duration::from_secs(1);

/// A brokering daemon whose bucket requests go through a [`Proxy`].
fn proxied(harness: &Harness, bucket: &TestBucket) -> (Proxy, Daemon) {
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    (proxy, daemon)
}

fn set_secrets(daemon: &Daemon, name: &str, secrets: Value) {
    let path = format!("/apps/{name}/secrets");
    let (status, body) = daemon.request("PUT", &path, Some(secrets));
    assert_eq!(status, 200, "{body}");
}

/// Issues an App token, returning its id and value.
fn issue(daemon: &Daemon, name: &str) -> (String, String) {
    let (status, body) = daemon.request("POST", &format!("/apps/{name}/tokens"), None);
    assert_eq!(status, 201, "{body}");
    let url = format!(
        "http://{}/apps/{name}/secrets",
        daemon.broker.expect("the daemon brokers secrets")
    );
    assert_eq!(body["url"], url, "{body}");
    (
        body["id"].as_str().unwrap().to_string(),
        body["token"].as_str().unwrap().to_string(),
    )
}

fn fetch(daemon: &Daemon, name: &str, token: Option<&str>) -> (u16, Value) {
    daemon.broker_request(&format!("/apps/{name}/secrets"), token)
}

fn shop_secrets() -> Value {
    json!({ "API_KEY": API_KEY, "DATABASE_URL": DATABASE_URL })
}

#[test]
fn a_valid_token_fetches_secrets_that_the_bucket_holds_only_encrypted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket, &identity());
    daemon.create_app("shop");

    set_secrets(&daemon, "shop", shop_secrets());
    let (_, token) = issue(&daemon, "shop");

    let (status, body) = fetch(&daemon, "shop", Some(&token));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "secrets": shop_secrets() }));

    let keys = bucket.all_keys();
    assert!(
        keys.iter()
            .any(|key| key.starts_with("_organism/secrets/shop/")),
        "{keys:?}"
    );
    for key in &keys {
        let object = bucket.get(key).unwrap_or_default();
        for plaintext in [API_KEY, DATABASE_URL, "API_KEY", &token] {
            assert!(
                !object.contains(plaintext),
                "{key} holds {plaintext:?} in plaintext"
            );
        }
    }

    // A new set replaces the old one whole.
    set_secrets(&daemon, "shop", json!({ "API_KEY": "rotated" }));
    let (status, body) = fetch(&daemon, "shop", Some(&token));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "secrets": { "API_KEY": "rotated" } }));
}

#[test]
fn refuses_revoked_foreign_and_missing_tokens() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket, &identity());
    daemon.create_app("shop");
    daemon.create_app("blog");
    set_secrets(&daemon, "shop", shop_secrets());
    set_secrets(&daemon, "blog", json!({ "BLOG_KEY": "blog-only" }));
    let (revoked_id, revoked) = issue(&daemon, "shop");
    let (_, kept) = issue(&daemon, "shop");
    let (_, blog) = issue(&daemon, "blog");

    assert_eq!(fetch(&daemon, "shop", Some(&revoked)).0, 200);
    let (status, _) = daemon.request("DELETE", &format!("/apps/shop/tokens/{revoked_id}"), None);
    assert_eq!(status, 204);

    for token in [
        Some(revoked.as_str()),
        Some(blog.as_str()),
        Some("not-a-token"),
        Some(""),
        None,
    ] {
        let (status, body) = fetch(&daemon, "shop", token);
        assert_eq!(status, 401, "{token:?}: {body}");
        assert!(!body.to_string().contains(API_KEY), "{body}");
    }
    // An App token never unlocks an App that doesn't exist either.
    assert_eq!(fetch(&daemon, "nope", Some(&kept)).0, 401);
    // The other App's token still fetches its own App's secrets, and the
    // App's remaining token keeps working.
    assert_eq!(
        fetch(&daemon, "blog", Some(&blog)).1,
        json!({ "secrets": { "BLOG_KEY": "blog-only" } })
    );
    assert_eq!(fetch(&daemon, "shop", Some(&kept)).0, 200);

    let (status, _) = daemon.request("DELETE", &format!("/apps/shop/tokens/{revoked_id}"), None);
    assert_eq!(status, 404);
    // The secrets endpoint is the broker listener's only route.
    assert_eq!(daemon.broker_request("/status", Some(&kept)).0, 404);
}

#[test]
fn secrets_and_tokens_survive_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();
    let mut daemon = brokered(&harness, &bucket, &identity);
    daemon.create_app("shop");
    set_secrets(&daemon, "shop", shop_secrets());
    let (_, token) = issue(&daemon, "shop");
    daemon.stop();

    // The broker serves before the restart restores shop, and answers 401
    // for an App it doesn't track yet.
    let daemon = brokered(&harness, &bucket, &identity);
    daemon.wait_restored();
    let (status, body) = fetch(&daemon, "shop", Some(&token));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "secrets": shop_secrets() }));
}

#[test]
fn deleting_an_app_deletes_its_secrets_and_tokens() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket, &identity());
    daemon.create_app("shop");
    set_secrets(&daemon, "shop", shop_secrets());
    let (_, token) = issue(&daemon, "shop");
    assert!(!bucket.keys("_organism/secrets/shop").is_empty());

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(bucket.keys("_organism/secrets/shop"), Vec::<String>::new());
    assert_eq!(fetch(&daemon, "shop", Some(&token)).0, 401);

    // A new App of the same name starts with no secrets, and the old token
    // unlocks nothing.
    daemon.create_app("shop");
    assert_eq!(fetch(&daemon, "shop", Some(&token)).0, 401);
    let (_, fresh) = issue(&daemon, "shop");
    // An abandoned pre-upgrade write to the legacy key must not become the
    // recreated App's secrets, even if it arrives after cleanup.
    bucket.put(
        "_organism/secrets/shop/secrets.age",
        "late legacy ciphertext",
    );
    assert_eq!(
        fetch(&daemon, "shop", Some(&fresh)).1,
        json!({ "secrets": {} })
    );
    // A deleted App takes no secrets.
    let (status, _) = daemon.request("PUT", "/apps/gone/secrets", Some(json!({})));
    assert_eq!(status, 404);
}

#[test]
fn refuses_invalid_secret_names() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket, &identity());
    daemon.create_app("shop");

    let bad = json!({ "not-a-name": "value" });
    let (status, body) = daemon.request("PUT", "/apps/shop/secrets", Some(bad));
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.request("PUT", "/apps/shop/secrets", Some(json!({ "N": 1 })));
    assert_eq!(status, 400, "{body}");
}

#[test]
fn without_a_broker_secrets_are_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let (status, body) = daemon.request("PUT", "/apps/shop/secrets", Some(shop_secrets()));
    assert_eq!(status, 409, "{body}");
    let (status, body) = daemon.request("POST", "/apps/shop/tokens", None);
    assert_eq!(status, 409, "{body}");
    assert!(bucket.keys("_organism/secrets").is_empty());
}

#[test]
fn refuses_to_broker_without_a_valid_identity() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    for identity in ["", "AGE-SECRET-KEY-1NOTAKEY"] {
        let output = harness.daemon_refusal(
            &bucket,
            DaemonConfig {
                secrets_identity: Some(identity.to_string()),
                ..DaemonConfig::default()
            },
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("organism-secrets-identity"), "{stderr}");
        assert!(stderr.contains("age X25519 identity"), "{stderr}");
        assert!(!stderr.contains("NOTAKEY"), "{stderr}");
    }
}

#[test]
fn refuses_to_broker_without_its_identity_file() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    // Named by secrets.identityFile, then as the systemd credential.
    for credential in [false, true] {
        let output = harness.daemon_refusal(
            &bucket,
            DaemonConfig {
                secrets_listen: Some("127.0.0.1:0".to_string()),
                secrets_identity_credential: credential,
                ..DaemonConfig::default()
            },
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("read the secrets identity from ")
                && stderr.contains("organism-secrets-identity"),
            "{stderr}"
        );
    }
    assert!(bucket.keys("_organism").is_empty(), "took the Bucket lease");
}

#[test]
fn refuses_to_start_with_the_identity_in_its_environment() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();

    // Even beside a valid identity file, and with no broker at all.
    for secrets_identity in [Some(identity.clone()), None] {
        let output = harness.daemon_refusal(
            &bucket,
            DaemonConfig {
                secrets_identity,
                env: vec![("ORGANISM_SECRETS_IDENTITY".to_string(), identity.clone())],
                ..DaemonConfig::default()
            },
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("ORGANISM_SECRETS_IDENTITY is set")
                && stderr.contains("secrets.identityFile"),
            "{stderr}"
        );
        assert!(
            !stderr.contains(&identity),
            "the refusal repeated the identity"
        );
    }
    assert!(bucket.keys("_organism").is_empty(), "took the Bucket lease");
}

#[test]
fn brokers_with_the_identity_from_the_systemd_credential() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            secrets_identity: Some(identity()),
            secrets_identity_credential: true,
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    set_secrets(&daemon, "shop", shop_secrets());
    let (_, token) = issue(&daemon, "shop");
    let (status, body) = fetch(&daemon, "shop", Some(&token));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "secrets": shop_secrets() }));
}

#[test]
fn a_fetch_delayed_across_a_revoke_and_rotation_never_reads_the_new_secrets() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, daemon) = proxied(&harness, &bucket);
    daemon.create_app("shop");
    set_secrets(&daemon, "shop", shop_secrets());
    let (id, token) = issue(&daemon, "shop");

    thread::scope(|scope| {
        proxy.stall();
        let fetched = scope.spawn(|| fetch(&daemon, "shop", Some(&token)));
        // The fetch now waits on reading the App's tokens.
        thread::sleep(SETTLE);
        let revoked =
            scope.spawn(|| daemon.request("DELETE", &format!("/apps/shop/tokens/{id}"), None));
        let rotated = scope.spawn(|| {
            let rotated = json!({ "API_KEY": "rotated" });
            daemon.request("PUT", "/apps/shop/secrets", Some(rotated))
        });
        thread::sleep(SETTLE);
        proxy.resume();

        let (status, body) = fetched.join().unwrap();
        assert!(
            status == 401 || body == json!({ "secrets": shop_secrets() }),
            "{status}: {body}"
        );
        assert_eq!(revoked.join().unwrap().0, 204);
        assert_eq!(rotated.join().unwrap().0, 200);
    });
    assert_eq!(fetch(&daemon, "shop", Some(&token)).0, 401);
}

#[test]
fn a_fetch_delayed_across_a_delete_and_recreate_never_reads_the_new_apps_secrets() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, daemon) = proxied(&harness, &bucket);
    daemon.create_app("shop");
    set_secrets(&daemon, "shop", shop_secrets());
    let (_, token) = issue(&daemon, "shop");

    thread::scope(|scope| {
        proxy.stall();
        let fetched = scope.spawn(|| fetch(&daemon, "shop", Some(&token)));
        thread::sleep(SETTLE);
        let deleted = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        thread::sleep(SETTLE);
        proxy.resume();

        let (status, body) = deleted.join().unwrap();
        assert_eq!(status, 204, "{body}");
        daemon.create_app("shop");
        set_secrets(&daemon, "shop", json!({ "API_KEY": "recreated" }));

        let (status, body) = fetched.join().unwrap();
        assert!(
            status == 401 || body == json!({ "secrets": shop_secrets() }),
            "{status}: {body}"
        );
    });
    // The old incarnation's token never unlocks its replacement.
    assert_eq!(fetch(&daemon, "shop", Some(&token)).0, 401);
    let (_, fresh) = issue(&daemon, "shop");
    assert_eq!(
        fetch(&daemon, "shop", Some(&fresh)).1,
        json!({ "secrets": { "API_KEY": "recreated" } })
    );
}

#[test]
fn a_slow_read_for_one_app_never_holds_up_another() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, daemon) = proxied(&harness, &bucket);
    daemon.create_app("shop");
    daemon.create_app("blog");
    set_secrets(&daemon, "shop", shop_secrets());
    set_secrets(&daemon, "blog", json!({ "BLOG_KEY": "blog-only" }));
    let (_, shop) = issue(&daemon, "shop");
    let (revoked_id, revoked) = issue(&daemon, "blog");
    let (_, kept) = issue(&daemon, "blog");

    proxy.hold_matching("_organism/secrets/shop/");
    thread::scope(|scope| {
        let started = Instant::now();
        let stuck = scope.spawn(|| fetch(&daemon, "shop", Some(&shop)));
        // The shop fetch now holds its App's lock, waiting on the bucket.
        thread::sleep(SETTLE);

        assert_eq!(
            fetch(&daemon, "blog", Some(&kept)).1,
            json!({ "secrets": { "BLOG_KEY": "blog-only" } })
        );
        set_secrets(&daemon, "blog", json!({ "BLOG_KEY": "rotated" }));
        let path = format!("/apps/blog/tokens/{revoked_id}");
        assert_eq!(daemon.request("DELETE", &path, None).0, 204);
        assert_eq!(fetch(&daemon, "blog", Some(&revoked)).0, 401);
        assert_eq!(
            fetch(&daemon, "blog", Some(&kept)).1,
            json!({ "secrets": { "BLOG_KEY": "rotated" } })
        );
        // A bearer that isn't shaped like an App token is refused at once,
        // without waiting for the stuck App's lock.
        let refused = Instant::now();
        assert_eq!(fetch(&daemon, "shop", Some("not-a-token")).0, 401);
        assert!(refused.elapsed() < Duration::from_secs(2));
        assert!(!stuck.is_finished(), "the shop fetch was never held");

        // The stuck fetch gives up at its deadline rather than hang.
        let (status, body) = stuck.join().unwrap();
        assert_eq!(status, 500, "{body}");
        assert!(started.elapsed() < Duration::from_secs(20));
    });
    proxy.release_held();
    assert_eq!(
        fetch(&daemon, "shop", Some(&shop)).1,
        json!({ "secrets": shop_secrets() })
    );
}
