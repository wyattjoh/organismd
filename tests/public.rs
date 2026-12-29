//! Each Worker of an App's Commit may name public hostnames under the
//! Organism's `public` domains, which Cloudflare Tunnel and Pingap serve.
//! These tests cover them through the API (when they are allowed, which
//! hostnames a Worker may take, and how a Commit sets and drops them) and,
//! against fake `pingap` and `cloudflared`, the routes organismd keeps and
//! the children it runs.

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
    daemon.create_app("shop");
    let web = daemon.stage(harness::greeter("web"));
    refused(
        &daemon,
        "POST",
        "/apps/shop/commit",
        json!({
            "workers": [member(&web, "web", &["web.example.com"])],
            "defaultScript": "web",
        }),
        400,
        "public hostnames are not enabled",
    );
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["public"]["domains"], json!([]), "{status}");
}

/// One Worker of a Commit of `workers`, with `hostnames` as its public
/// hostnames.
fn member(artifact: &str, script: &str, hostnames: &[&str]) -> Value {
    json!({
        "artifact": artifact,
        "script": script,
        "service": null,
        "public": (!hostnames.is_empty()).then(|| json!({ "hostnames": hostnames })),
    })
}

/// Creates the App `app` and Commits it one Worker, under the App's name,
/// with `hostnames` as its public hostnames, and returns its view.
fn public_app(daemon: &Daemon, app: &str, hostnames: &[&str]) -> Value {
    daemon.create_app(app);
    publish(daemon, app, hostnames)
}

/// Commits the App `app` one Worker, under the App's name, with
/// `hostnames` as its public hostnames, and returns its view.
fn publish(daemon: &Daemon, app: &str, hostnames: &[&str]) -> Value {
    let artifact = daemon.stage(harness::greeter(app));
    let request = json!({ "workers": [member(&artifact, app, hostnames)], "defaultScript": app });
    let (status, body) = daemon.request("POST", &format!("/apps/{app}/commit"), Some(request));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    daemon.request("GET", &format!("/apps/{app}"), None).1
}

#[test]
fn each_worker_takes_public_hostnames_no_other_app_holds() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let daemon = harness.daemon_with(&bucket, public(&fakes));
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        status["public"]["domains"],
        json!(["example.com", "apps.example.net"]),
        "{status}"
    );

    let blog = public_app(&daemon, "blog", &["blog.example.com"]);
    daemon.create_app("shop");
    let api = daemon.stage(harness::greeter("api"));
    let web = daemon.stage(harness::greeter("web"));
    let commit = |workers: Value| {
        let request = json!({ "workers": workers, "defaultScript": "web" });
        daemon.request("POST", "/apps/shop/commit", Some(request))
    };

    // Each Worker's hostnames route to the App's Instance.
    let (status, body) = commit(json!([
        member(&api, "api", &["api.apps.example.net"]),
        member(&web, "web", &["Web.Example.com.", "www.example.com"]),
    ]));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    routed(
        &daemon,
        &[
            ("blog.example.com", port(&blog)),
            ("api.apps.example.net", port(&shop)),
            ("web.example.com", port(&shop)),
            ("www.example.com", port(&shop)),
        ],
    );
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(
        view["workers"][1]["public"],
        json!({
            "hostnames": ["web.example.com", "www.example.com"],
            "urls": ["https://web.example.com", "https://www.example.com"],
        }),
        "{view}"
    );

    // A hostname another App holds, outside the domains, or listed twice
    // is refused, and changes nothing.
    for (hostnames, code, says) in [
        (
            &["blog.example.com"][..],
            409,
            "blog.example.com is a public hostname of App blog",
        ),
        (&["web.example.org"], 400, "public.hostnames: "),
        (&["a.web.example.com"], 400, "public.hostnames: "),
        (
            &["api.apps.example.net"],
            400,
            "api.apps.example.net is listed twice",
        ),
    ] {
        let (status, body) = commit(json!([
            member(&api, "api", &["api.apps.example.net"]),
            member(&web, "web", hostnames),
        ]));
        assert_eq!(status, code, "{hostnames:?}: {body}");
        assert!(body.to_string().contains(says), "{hostnames:?}: {body}");
    }
    daemon.create_app("store");
    let store = daemon.stage(harness::greeter("store"));
    refused(
        &daemon,
        "POST",
        "/apps/store/commit",
        json!({
            "workers": [member(&store, "store", &["www.example.com"])],
            "defaultScript": "store",
        }),
        409,
        "www.example.com is a public hostname of App shop",
    );

    // A hostname a Commit drops loses its route.
    let (status, body) = commit(json!([member(&web, "web", &["web.example.com"])]));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    // The change Rolled the App onto its other slot.
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    routed(
        &daemon,
        &[
            ("blog.example.com", port(&blog)),
            ("web.example.com", port(&shop)),
        ],
    );
}

#[test]
fn a_commit_takes_as_many_public_hostnames_as_its_limit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let daemon = harness.daemon_with(&bucket, public(&fakes));

    let hostnames: Vec<String> = (0..65).map(|name| format!("h{name}.example.com")).collect();
    let hostnames: Vec<&str> = hostnames.iter().map(String::as_str).collect();
    let shop = public_app(&daemon, "shop", &hostnames[..64]);
    let routes: Vec<(&str, u64)> = (hostnames[..64].iter())
        .map(|hostname| (*hostname, port(&shop)))
        .collect();
    routed(&daemon, &routes);

    let artifact = daemon.stage(harness::greeter("shop"));
    refused(
        &daemon,
        "POST",
        "/apps/shop/commit",
        json!({ "workers": [member(&artifact, "shop", &hostnames)], "defaultScript": "shop" }),
        400,
        "workers[].public.hostnames: a Commit takes at most 64 public hostnames, not 65",
    );
    routed(&daemon, &routes);
}

#[test]
fn a_dropped_hostname_is_free_and_the_registry_keeps_each_workers() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let mut daemon = harness.daemon_with(&bucket, public(&fakes));
    let hostnames = |view: &Value| view["workers"][0]["public"]["hostnames"].clone();

    public_app(&daemon, "shop", &["shop.example.com"]);
    daemon.create_app("store");
    let store = daemon.stage(harness::greeter("store"));
    let taking = json!({
        "workers": [member(&store, "store", &["shop.example.com"])],
        "defaultScript": "store",
    });
    refused(
        &daemon,
        "POST",
        "/apps/store/commit",
        taking.clone(),
        409,
        "shop.example.com is a public hostname of App shop",
    );

    // Once shop's Commit drops it, its hostname is free.
    let shop = publish(&daemon, "shop", &[]);
    assert!(shop["workers"][0].get("public").is_none(), "{shop}");
    let (status, body) = daemon.request("POST", "/apps/store/commit", Some(taking));
    assert_eq!(status, 200, "{body}");

    // The Registry keeps each Worker's hostnames across a restart.
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, public(&fakes));
    daemon.wait_for_log("restored App shop", RESTORE_TIMEOUT);
    daemon.wait_for_log("restored App store", RESTORE_TIMEOUT);
    let (_, store) = daemon.request("GET", "/apps/store", None);
    assert_eq!(hostnames(&store), json!(["shop.example.com"]), "{store}");
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    assert!(shop["workers"][0].get("public").is_none(), "{shop}");
}

/// Waits until Pingap's config routes exactly `routes`, host to address.
fn routed(daemon: &Daemon, routes: &[(&str, u64)]) {
    let wanted: std::collections::BTreeMap<String, String> = (routes.iter())
        .map(|(host, port)| (host.to_string(), format!("127.0.0.1:{port}")))
        .collect();
    let deadline = std::time::Instant::now() + ROUTE_TIMEOUT;
    while pingap_routes(&daemon.data_dir) != wanted {
        assert!(
            std::time::Instant::now() < deadline,
            "Pingap routes {:?}, wanted {wanted:?}\n{}",
            pingap_routes(&daemon.data_dir),
            daemon.logs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn port(app: &Value) -> u64 {
    app["port"].as_u64().unwrap()
}

#[test]
fn pingap_routes_each_public_app_to_its_instance() {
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

    // A public Worker's App gets a route; another App doesn't.
    let shop = public_app(&daemon, "shop", &["shop.example.com"]);
    daemon.create_app("private");
    routed(&daemon, &[("shop.example.com", port(&shop))]);

    // A changed hostname moves the route; a Roll moves it to the new Instance.
    publish(&daemon, "shop", &["store.example.com"]);
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    routed(&daemon, &[("store.example.com", port(&shop))]);
    let (status, rolled) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{rolled}");
    assert_ne!(port(&rolled), port(&shop), "{rolled}");
    routed(&daemon, &[("store.example.com", port(&rolled))]);
    // Pingap serves the new port, and the old Instance is gone. (The log no
    // longer orders the swap before the old Instance's handoff; the Roll's
    // overlap is covered by workerd_activation's
    // routed_commit_roll_overlaps_until_registry_ack_and_hands_off_the_live_object.)
    let logs = daemon.logs();
    assert!(
        logs.contains(&format!(
            "Pingap serves the public routes: shop on {}",
            port(&rolled)
        )),
        "{logs}"
    );
    assert!(!harness::process_alive(
        shop["instances"][0]["pid"].as_u64().unwrap() as u32
    ));

    // A daemon restart serves the routes again; a Commit dropping the
    // hostname, or deleting the App, drops its route.
    daemon.stop();
    assert!(fakes.running("pingap").is_none() && fakes.running("cloudflared").is_none());
    assert!(fakes.log("pingap").contains(&format!("stop {pingap}")));
    assert!(fakes.log("cloudflared").contains(&format!("stop {tunnel}")));
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("restored App shop", RESTORE_TIMEOUT);
    routed(&daemon, &[("store.example.com", port(&rolled))]);
    public_app(&daemon, "blog", &["blog.apps.example.net"]);
    publish(&daemon, "shop", &[]);
    let (_, blog) = daemon.request("GET", "/apps/blog", None);
    routed(&daemon, &[("blog.apps.example.net", port(&blog))]);
    let (status, body) = daemon.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{body}");
    routed(&daemon, &[]);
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

#[test]
fn a_commit_changes_hostnames_only_once_it_is_acknowledged() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..public(&fakes)
        },
    );
    daemon.create_app("shop");
    let web = daemon.stage(harness::greeter("web"));
    let commit = |hostnames: &[&str]| {
        let request = json!({
            "workers": [member(&web, "web", hostnames)],
            "defaultScript": "web",
        });
        daemon.request("POST", "/apps/shop/commit", Some(request))
    };
    let (status, body) = commit(&["old.example.com", "kept.example.com"]);
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    routed(
        &daemon,
        &[
            ("old.example.com", port(&shop)),
            ("kept.example.com", port(&shop)),
        ],
    );

    // While the replacement Instance waits for its Registry write, the
    // hostnames are the old Commit's, on the old Instance: no route drops
    // or appears before the Commit is acknowledged.
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    std::thread::scope(|scope| {
        let committing = scope.spawn(|| commit(&["kept.example.com", "new.example.com"]));
        wait_until("the Commit's Registry write", ROUTE_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        std::thread::sleep(Duration::from_secs(1));
        routed(
            &daemon,
            &[
                ("old.example.com", port(&shop)),
                ("kept.example.com", port(&shop)),
            ],
        );
        proxy.forward_held();
        let (status, body) = committing.join().unwrap();
        assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    });
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    routed(
        &daemon,
        &[
            ("kept.example.com", port(&shop)),
            ("new.example.com", port(&shop)),
        ],
    );
}
