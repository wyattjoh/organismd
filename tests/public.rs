//! An App may ask for a public hostname under the Organism's `public`
//! domains, which Cloudflare Tunnel and Pingap serve. These tests cover the
//! setting through the API (when it is allowed, which hostnames an App may
//! take, and how a change sets and clears it) and, against fake `pingap`
//! and `cloudflared`, the routes organismd keeps and the children it runs.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, FakePublic, Harness, pingap_routes, wait_until};
use serde_json::{Value, json};

const RESTORE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a route change may take to reach Pingap's files and be served.
const ROUTE_TIMEOUT: Duration = Duration::from_secs(30);

/// A daemon config with a `public` section for `example.com` and
/// `apps.example.net`, run against `fakes`.
fn public(fakes: &FakePublic) -> DaemonConfig {
    DaemonConfig {
        public: Some(fakes.config(&["example.com", "apps.example.net"])),
        env: vec![("PATH".to_string(), fakes.path())],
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
    let fakes = FakePublic::default();
    let mut daemon = harness.daemon_with(&bucket, public(&fakes));

    // Without a hostname, the App asks for <app>.<first domain>.
    let shop = daemon.create_app_with(json!({ "name": "shop", "public": {} }));
    assert_eq!(shop["public"], endpoint("shop.example.com"), "{shop}");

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
    assert_eq!(store["public"], endpoint("store.apps.example.net"));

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
    assert_eq!(store["public"], endpoint("store.apps.example.net"));
    let (status, store) = daemon.request(
        "PATCH",
        "/apps/store",
        Some(json!({ "public": { "hostname": "store.example.com" } })),
    );
    assert_eq!(status, 200, "{store}");
    assert_eq!(store["public"], endpoint("store.example.com"));
    // A change that leaves it out keeps it.
    let (status, store) = daemon.request("PATCH", "/apps/store", Some(json!({ "env": {} })));
    assert_eq!(status, 200, "{store}");
    assert_eq!(store["public"], endpoint("store.example.com"));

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
    let daemon = harness.daemon_with(&bucket, public(&fakes));
    daemon.wait_for_log("restored App shop", RESTORE_TIMEOUT);
    daemon.wait_for_log("restored App store", RESTORE_TIMEOUT);
    let (_, store) = daemon.request("GET", "/apps/store", None);
    assert_eq!(store["public"], endpoint("shop.example.com"));
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    assert!(shop.get("public").is_none(), "{shop}");
}

/// An App's public endpoint as its view reports it.
fn endpoint(hostname: &str) -> Value {
    json!({ "hostname": hostname, "url": format!("https://{hostname}") })
}

/// Waits until Pingap's config routes exactly `routes`, host to address.
fn routed(daemon: &Daemon, routes: &[(&str, u64)]) {
    let wanted: std::collections::BTreeMap<String, String> = (routes.iter())
        .map(|(host, port)| (host.to_string(), format!("127.0.0.1:{port}")))
        .collect();
    wait_until("Pingap's routes", ROUTE_TIMEOUT, || {
        (pingap_routes(&daemon.data_dir) == wanted).then_some(())
    });
}

fn port(app: &Value) -> u64 {
    app["port"].as_u64().unwrap()
}

#[test]
fn pingap_routes_each_public_app_to_its_node() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        ..public(&fakes)
    };
    let mut daemon = harness.daemon_with(&bucket, config());

    // organismd runs both children: Pingap on its config, the tunnel on
    // its private token file.
    let pingap = wait_until("pingap to start", ROUTE_TIMEOUT, || fakes.running("pingap"));
    let tunnel = wait_until("cloudflared to start", ROUTE_TIMEOUT, || {
        fakes.running("cloudflared")
    });
    let started = fakes.log("pingap").join("\n");
    assert!(
        started.contains("public/pingap?separation --autoreload"),
        "{started}"
    );
    let started = fakes.log("cloudflared").join("\n");
    assert!(
        started.contains(&format!(
            "tunnel --no-autoupdate --metrics 127.0.0.1:0 run --token-file {}",
            fakes.token().display()
        )),
        "{started}"
    );

    // A public App gets a route; another App doesn't.
    let shop = daemon.create_app_with(json!({ "name": "shop", "public": {} }));
    daemon.create_app("private");
    routed(&daemon, &[("shop.example.com", port(&shop))]);

    // A changed hostname moves the route; a Roll moves it to the new Node.
    let (status, shop) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "public": { "hostname": "store.example.com" } })),
    );
    assert_eq!(status, 200, "{shop}");
    routed(&daemon, &[("store.example.com", port(&shop))]);
    daemon.commit_artifact("shop", harness::greeter("hello"));
    // Creating `private` shrank shop's share, so its PATCH may have Rolled.
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    let old = shop["nodes"][0]["generation"].as_u64().unwrap();
    let (status, rolled) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 200, "{rolled}");
    assert_ne!(port(&rolled), port(&shop), "{rolled}");
    routed(&daemon, &[("store.example.com", port(&rolled))]);
    // The old Node handed off only once Pingap served the new port.
    let logs = daemon.logs();
    let swapped = logs
        .find(&format!(
            "serving on public port 127.0.0.1:{} after the Roll",
            port(&rolled)
        ))
        .unwrap_or_else(|| panic!("{logs}"));
    let served = logs[swapped..]
        .find(&format!(
            "Pingap serves the public routes: shop on {}",
            port(&rolled)
        ))
        .unwrap_or_else(|| panic!("{logs}"));
    let handoff = logs[swapped..]
        .find(&format!("[shop/{old}] organism: node exited"))
        .unwrap_or_else(|| panic!("{logs}"));
    assert!(served < handoff, "{logs}");

    // A daemon restart serves the routes again; dropping the setting, or
    // deleting the App, drops its route.
    daemon.stop();
    assert!(fakes.running("pingap").is_none() && fakes.running("cloudflared").is_none());
    assert!(fakes.log("pingap").contains(&format!("stop {pingap}")));
    assert!(fakes.log("cloudflared").contains(&format!("stop {tunnel}")));
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("restored App shop", RESTORE_TIMEOUT);
    routed(&daemon, &[("store.example.com", port(&rolled))]);
    daemon.create_app_with(
        json!({ "name": "blog", "public": { "hostname": "blog.apps.example.net" } }),
    );
    let (status, _) = daemon.request("PATCH", "/apps/shop", Some(json!({ "public": null })));
    assert_eq!(status, 200);
    let (_, blog) = daemon.request("GET", "/apps/blog", None);
    routed(&daemon, &[("blog.apps.example.net", port(&blog))]);
    let (status, body) = daemon.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{body}");
    routed(&daemon, &[]);
    assert!(
        daemon
            .logs()
            .contains("removed the public route of App blog")
    );
}

#[test]
fn losing_the_lease_kills_pingap_and_the_tunnel() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            lease_ttl_seconds: Some(6),
            ..public(&fakes)
        },
    );
    let pingap = wait_until("pingap to start", ROUTE_TIMEOUT, || fakes.running("pingap"));
    let tunnel = wait_until("cloudflared to start", ROUTE_TIMEOUT, || {
        fakes.running("cloudflared")
    });
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );
    let status = daemon.wait(Duration::from_secs(6));
    assert!(!status.success());
    for pid in [pingap, tunnel] {
        assert!(!harness::process_alive(pid), "{pid} survived");
    }
    // Killed, not stopped: neither logged a graceful stop.
    assert!(!fakes.log("pingap").contains(&format!("stop {pingap}")));
    assert!(!fakes.log("cloudflared").contains(&format!("stop {tunnel}")));
}

#[test]
fn refuses_a_tunnel_token_others_can_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    std::fs::set_permissions(fakes.token(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = harness.daemon_refusal(&bucket, public(&fakes));
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(
        bucket.get("_organism/lease.json").is_none(),
        "the lease was never taken"
    );
}
