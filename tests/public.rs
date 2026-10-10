//! An App may ask for a public hostname under the Organism's `public`
//! domains, which Cloudflare Tunnel and Pingap will serve. These tests cover
//! the setting through the API: when it is allowed, which hostnames an App
//! may take, and how a change sets and clears it.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, free_port};
use serde_json::{Value, json};

const RESTORE_TIMEOUT: Duration = Duration::from_secs(30);

/// A daemon config with a `public` section for `example.com` and
/// `apps.example.net`.
fn public() -> DaemonConfig {
    DaemonConfig {
        public: Some(json!({
            "domains": ["example.com", "apps.example.net"],
            "tunnelTokenFile": "/nonexistent/tunnel-token",
            "pingap": { "listen": format!("127.0.0.1:{}", free_port()) },
        })),
        ..DaemonConfig::default()
    }
}

fn refused(daemon: &Daemon, method: &str, path: &str, body: Value, code: u16, says: &str) {
    let (status, answer) = daemon.request(method, path, Some(body.clone()));
    assert_eq!(status, code, "{method} {path} {body}: {answer}");
    assert!(answer.to_string().contains(says), "{answer}");
}

#[test]
fn a_public_hostname_needs_the_public_config() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    refused(
        &daemon,
        "POST",
        "/apps",
        json!({ "name": "shop", "public": {} }),
        400,
        "public hostnames are not enabled",
    );
    let shop = daemon.create_app("shop");
    assert!(shop.get("public").is_none(), "{shop}");
    refused(
        &daemon,
        "PATCH",
        "/apps/shop",
        json!({ "public": { "hostname": "shop.example.com" } }),
        400,
        "public hostnames are not enabled",
    );
    // Clearing what isn't set needs no config.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "public": null })));
    assert_eq!(status, 200, "{body}");
}

#[test]
fn an_app_takes_a_public_hostname_no_other_app_holds() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, public());

    // Without a hostname, the App asks for <app>.<first domain>.
    let shop = daemon.create_app_with(json!({ "name": "shop", "public": {} }));
    assert_eq!(shop["public"], json!({}), "{shop}");

    // Another App can't take it, nor a hostname outside the domains.
    refused(
        &daemon,
        "POST",
        "/apps",
        json!({ "name": "store", "public": { "hostname": "shop.example.com" } }),
        409,
        "shop.example.com is the public hostname of App shop",
    );
    for hostname in [
        "store.example.org",
        "example.com",
        "a.store.example.com",
        "store_1.example.com",
    ] {
        refused(
            &daemon,
            "POST",
            "/apps",
            json!({ "name": "store", "public": { "hostname": hostname } }),
            400,
            "public.hostname: ",
        );
    }
    let store = daemon.create_app_with(
        json!({ "name": "store", "public": { "hostname": "Store.Apps.Example.net." } }),
    );
    assert_eq!(
        store["public"],
        json!({ "hostname": "store.apps.example.net" })
    );

    // A change is checked the same way, and leaves the App as it was when
    // refused.
    refused(
        &daemon,
        "PATCH",
        "/apps/store",
        json!({ "public": { "hostname": "shop.example.com" } }),
        409,
        "is the public hostname of App shop",
    );
    refused(
        &daemon,
        "PATCH",
        "/apps/store",
        json!({ "public": { "hostname": "store.example.org" } }),
        400,
        "public.hostname: ",
    );
    let (_, store) = daemon.request("GET", "/apps/store", None);
    assert_eq!(
        store["public"],
        json!({ "hostname": "store.apps.example.net" })
    );
    let (status, store) = daemon.request(
        "PATCH",
        "/apps/store",
        Some(json!({ "public": { "hostname": "store.example.com" } })),
    );
    assert_eq!(status, 200, "{store}");
    assert_eq!(store["public"], json!({ "hostname": "store.example.com" }));
    // A change that leaves it out keeps it.
    let (status, store) = daemon.request("PATCH", "/apps/store", Some(json!({ "env": {} })));
    assert_eq!(status, 200, "{store}");
    assert_eq!(store["public"], json!({ "hostname": "store.example.com" }));

    // Once shop drops its public endpoint, its hostname is free.
    let (status, shop) = daemon.request("PATCH", "/apps/shop", Some(json!({ "public": null })));
    assert_eq!(status, 200, "{shop}");
    assert!(shop.get("public").is_none(), "{shop}");
    let (status, store) = daemon.request(
        "PATCH",
        "/apps/store",
        Some(json!({ "public": { "hostname": "shop.example.com" } })),
    );
    assert_eq!(status, 200, "{store}");

    // The Registry keeps each App's setting across a restart.
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, public());
    daemon.wait_for_log("restored App shop", RESTORE_TIMEOUT);
    daemon.wait_for_log("restored App store", RESTORE_TIMEOUT);
    let (_, store) = daemon.request("GET", "/apps/store", None);
    assert_eq!(store["public"], json!({ "hostname": "shop.example.com" }));
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    assert!(shop.get("public").is_none(), "{shop}");
}
