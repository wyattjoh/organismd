//! organismd joins a tailnet through a `tailscaled` it runs itself, here a
//! fake one serving a fake LocalAPI, with auth keys minted from a fake
//! Tailscale API, and gives each live App a Tailscale Service there that
//! proxies straight to the App's Instance. No test reaches a real tailnet.

mod harness;

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness::layouts;
use harness::{
    CLIENT_SECRET, Daemon, DaemonConfig, FakePublic, FakeTailscaleApi, FakeTailscaled, Harness,
    TestBucket, pingap_routes, process_alive, signal, try_http_get, wait_until,
};
use serde_json::{Value, json};
use sha2::Digest as _;
use tempfile::TempDir;

const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than the first restart backoff of 1 s.
const RESTART_TIMEOUT: Duration = Duration::from_secs(20);
const LEASE_TTL: Duration = Duration::from_secs(6);

/// A daemon config running `fake` as its `tailscaled`, with keys from
/// `api`, the client secret in its environment, and `runtime` as its
/// `XDG_RUNTIME_DIR`.
fn tailnet(
    fake: &FakeTailscaled,
    api: &FakeTailscaleApi,
    runtime: &Path,
    data_dir: &Path,
) -> DaemonConfig {
    api.share_tailnet(fake);
    DaemonConfig {
        tailscale: Some(json!({
            "hostname": "organism-test",
            "tags": ["tag:organism", "tag:extra"],
            "apiUrl": api.url,
        })),
        data_dir: Some(data_dir.to_path_buf()),
        env: vec![
            ("PATH".to_string(), fake.path()),
            ("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string()),
            (
                "ORGANISM_TAILSCALE_CLIENT_SECRET".to_string(),
                CLIENT_SECRET.to_string(),
            ),
        ],
        ..DaemonConfig::default()
    }
}

fn tailscale_status(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    body["tailscale"].clone()
}

/// Waits until the node is `Running` with tailscaled at a pid other than
/// `not`, returning its status.
fn running(daemon: &Daemon, not: Option<u64>) -> Value {
    wait_until("the node to be Running", JOIN_TIMEOUT, || {
        let tailscale = tailscale_status(daemon);
        (tailscale["state"] == "Running"
            && tailscale["pid"].as_u64().is_some()
            && tailscale["pid"].as_u64() != not)
            .then_some(tailscale)
    })
}

fn pid(tailscale: &Value) -> u32 {
    tailscale["pid"].as_u64().expect("tailscaled's pid") as u32
}

fn refusal(harness: &Harness, bucket: &TestBucket, config: DaemonConfig) -> String {
    let output = harness.daemon_refusal(bucket, config);
    assert!(!output.status.success());
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The one directory organismd made in `base` for its tailscaled's socket.
fn socket_dir(base: &Path) -> PathBuf {
    let mut dirs = std::fs::read_dir(base)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with("organism-")
        });
    let dir = dirs.next().expect("a directory for tailscaled's socket");
    assert_eq!(dirs.next(), None);
    dir
}

/// The permission bits of `path` itself, special ones included.
fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn joins_with_a_minted_key_and_keeps_the_node_across_restarts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || tailnet(&fake, &api, runtime.path(), data.path());
    let mut daemon = harness.daemon_with(&bucket, config());

    let tailscale = running(&daemon, None);
    assert_eq!(tailscale["enabled"], true);
    assert_eq!(tailscale["dnsName"], "organism-test.fake-tailnet.ts.net");
    assert_eq!(tailscale["magicDnsSuffix"], "fake-tailnet.ts.net");
    assert_eq!(tailscale["tags"], json!(["tag:organism", "tag:extra"]));
    assert_eq!(tailscale["restarts"], 0);

    // One single-use, pre-authorized key carrying the node's tags.
    let keys = api.keys();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(
        keys[0]["capabilities"]["devices"]["create"],
        json!({
            "reusable": false,
            "ephemeral": false,
            "preauthorized": true,
            "tags": ["tag:organism", "tag:extra"],
        })
    );

    // tailscaled ran private and contained, joined through start then
    // login-interactive, and never saw the client secret.
    let spawn = &fake.events_named("spawn")[0];
    let args: Vec<&str> = spawn["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert!(args.contains(&"--no-logs-no-support"), "{args:?}");
    assert!(args.contains(&"--tun=userspace-networking"), "{args:?}");
    assert!(args.contains(&"--port=0"), "{args:?}");
    let state_dir = data.path().join("tailscale");
    assert!(
        args.contains(&format!("--statedir={}", state_dir.display()).as_str()),
        "{args:?}"
    );
    let socket = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--socket="))
        .unwrap();
    // The socket's mode lets anyone connect, so its directory must not.
    let socket_dir = socket_dir(runtime.path());
    assert_eq!(Path::new(socket).parent(), Some(socket_dir.as_path()));
    assert_eq!(mode(&socket_dir), 0o700);
    assert_eq!(spawn["home"], state_dir.display().to_string());
    let env: Vec<&str> = spawn["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key.as_str().unwrap())
        .collect();
    assert!(
        !env.iter()
            .any(|key| key.starts_with("ORGANISM_") || key.starts_with("AWS_")),
        "{env:?}"
    );
    wait_until("the node to let peers in", JOIN_TIMEOUT, || {
        (!fake.events_named("shields").is_empty()).then_some(())
    });
    let calls: Vec<Value> = fake
        .events()
        .into_iter()
        .filter(|event| event["event"] != "spawn")
        .collect();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[0]["event"], "start");
    assert_eq!(calls[0]["authKey"], "tskey-auth-fake1-secret");
    assert_eq!(
        calls[0]["prefs"],
        json!({
            "WantRunning": true,
            "Hostname": "organism-test",
            "AdvertiseTags": ["tag:organism", "tag:extra"],
            "ShieldsUp": true,
        })
    );
    assert_eq!(calls[1]["event"], "login-interactive");
    // It joined refusing every connection, and let peers in only once no
    // port of the node led to the host's loopback.
    assert_eq!(calls[2]["event"], "serve-config");
    assert_eq!(calls[2]["config"], json!({}));
    assert_eq!(calls[2]["closed"], true);
    assert_eq!(calls[3]["event"], "shields");
    assert_eq!(calls[3]["up"], false);
    assert_eq!(calls[3]["closed"], true);

    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains(
            "Tailscale: Running as organism-test.fake-tailnet.ts.net (tag:organism, tag:extra) on fake-tailnet.ts.net"
        ),
        "{printed}"
    );

    // tailscaled exiting on its own starts again as the same node.
    let first = pid(&tailscale);
    signal(first, libc::SIGKILL);
    let tailscale = wait_until("tailscaled to start again", RESTART_TIMEOUT, || {
        let tailscale = tailscale_status(&daemon);
        (tailscale["state"] == "Running"
            && tailscale["restarts"] == 1
            && tailscale["pid"].as_u64() != Some(first.into()))
        .then_some(tailscale)
    });
    assert!(
        daemon.logs().contains("tailscaled exited"),
        "{}",
        daemon.logs()
    );
    assert_eq!(api.keys().len(), 1);

    // A clean stop stops tailscaled after the Instances drain.
    let second = pid(&tailscale);
    daemon.stop();
    assert!(!process_alive(second), "tailscaled {second} survived");
    let logs = daemon.logs();
    let nodes = logs
        .find("stopping every Instance")
        .expect("Instances drained");
    let stopped = logs
        .find("stopping tailscaled")
        .expect("tailscaled stopped");
    assert!(nodes < stopped, "{logs}");

    // A restarted organismd reuses the persisted node and mints no key.
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, Some(second.into()));
    assert_eq!(api.keys().len(), 1);
    assert_eq!(api.token_requests().len(), 1);

    // The client secret appears nowhere it shouldn't.
    let status = daemon.request("GET", "/status", None).1.to_string();
    assert!(!status.contains(CLIENT_SECRET));
    assert!(!daemon.logs().contains(CLIENT_SECRET));
    assert!(!logs.contains(CLIENT_SECRET));
    for key in bucket.all_keys() {
        let body = bucket.get(&key).unwrap_or_default();
        assert!(!body.contains(CLIENT_SECRET), "{key}");
    }
}

#[test]
fn a_configured_port_reaches_tailscaled() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut config = tailnet(&fake, &api, runtime.path(), data.path());
    config.tailscale.as_mut().unwrap()["port"] = json!(41642);
    let daemon = harness.daemon_with(&bucket, config);

    running(&daemon, None);
    let args = &fake.events_named("spawn")[0]["args"];
    assert!(
        args.as_array().unwrap().contains(&json!("--port=41642")),
        "{args}"
    );
}

#[test]
fn a_failed_key_mint_is_retried_and_reported() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    api.fail_keys(1);
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));

    daemon.wait_for_log("fake outage", JOIN_TIMEOUT);
    // The error clears once the node, now running, has its ports closed.
    wait_until("the join to succeed", JOIN_TIMEOUT, || {
        let tailscale = tailscale_status(&daemon);
        (tailscale["state"] == "Running" && tailscale["error"].is_null()).then_some(())
    });
    assert_eq!(api.keys().len(), 1);
}

#[test]
fn a_joined_node_with_open_ports_refuses_peers_until_they_are_closed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || tailnet(&fake, &api, runtime.path(), data.path());
    let mut daemon = harness.daemon_with(&bucket, config());
    wait_until("the node to let peers in", JOIN_TIMEOUT, || {
        (!fake.events_named("shields").is_empty()).then_some(())
    });
    daemon.stop();

    // As a release before this one left it, already on the tailnet, and
    // with Serve refusing to close the ports.
    let open = json!({ "config": {}, "advertise": [] });
    std::fs::write(serving_file(data.path()), open.to_string()).unwrap();
    let outage = data.path().join("tailscale/fake-serve-config-outage");
    std::fs::write(&outage, "").unwrap();
    let before = fake.events_named("shields").len();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("fake serve-config outage", JOIN_TIMEOUT);
    assert_eq!(serving(data.path())["shieldsUp"], true);
    let tailscale = tailscale_status(&daemon);
    let error = tailscale["error"].as_str().unwrap_or_default();
    assert!(error.contains("close the node's ports"), "{tailscale}");

    std::fs::remove_file(&outage).unwrap();
    wait_until("the node to let peers in again", JOIN_TIMEOUT, || {
        (serving(data.path())["shieldsUp"] == false).then_some(())
    });
    let shields = fake.events_named("shields").split_off(before);
    assert_eq!(shields[0]["up"], true, "{shields:?}");
    let lowered = shields.last().unwrap();
    assert_eq!(lowered["up"], false, "{shields:?}");
    assert_eq!(lowered["closed"], true, "{shields:?}");
}

#[test]
fn a_node_logged_out_under_a_running_tailscaled_joins_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    let tailscale = running(&daemon, None);
    // The join is over once the node lets peers in; a logout before that fails
    // the join instead.
    wait_until("the node to let peers in", JOIN_TIMEOUT, || {
        (serving(data.path())["shieldsUp"] == false).then_some(())
    });

    let socket = fake.events_named("spawn")[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|arg| arg.as_str().unwrap().strip_prefix("--socket="))
        .unwrap()
        .to_string();
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    write!(
        stream,
        "POST /localapi/v0/logout HTTP/1.1\r\nHost: local-tailscaled.sock\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");

    // The next reconcile, here one an App's create prompts, finds the node
    // needing a login and joins it again with a fresh key.
    deploy(&daemon, "shop");
    wait_serving(data.path(), &["svc:shop"]);
    assert_eq!(api.keys().len(), 2);
    assert!(daemon.logs().contains("the node left the tailnet"));
    assert_eq!(pid(&running(&daemon, None)), pid(&tailscale));
}

#[test]
fn losing_the_lease_kills_tailscaled() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            ..tailnet(&fake, &api, runtime.path(), data.path())
        },
    );
    let tailscaled = pid(&running(&daemon, None));

    // Another daemon's write replaces the lease, so the next renewal fails.
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );
    let status = daemon.wait(LEASE_TTL);
    assert!(!status.success());
    assert!(
        !process_alive(tailscaled),
        "tailscaled {tailscaled} survived"
    );
    let logs = daemon.logs();
    assert!(logs.contains("lost the Bucket lease"), "{logs}");
    assert!(!logs.contains("stopping tailscaled"), "{logs}");
}

#[test]
fn refuses_to_start_without_what_the_node_needs() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    let fake = FakeTailscaled::new("1.102.4");
    let mut config = tailnet(&fake, &api, runtime.path(), data.path());
    config
        .env
        .retain(|(key, _)| key != "ORGANISM_TAILSCALE_CLIENT_SECRET");
    let output = refusal(&harness, &bucket, config);
    assert!(
        output.contains("ORGANISM_TAILSCALE_CLIENT_SECRET"),
        "{output}"
    );

    let old = FakeTailscaled::new("1.98.8");
    let output = refusal(
        &harness,
        &bucket,
        tailnet(&old, &api, runtime.path(), data.path()),
    );
    assert!(
        output
            .contains("tailscaled on PATH is version 1.98.8, but organismd needs 1.98.9 or newer"),
        "{output}"
    );

    // Far past sun_path, however deep the data directory is.
    let deep = format!("/tmp/{}", "d".repeat(120));
    let output = refusal(
        &harness,
        &bucket,
        tailnet(&fake, &api, Path::new(&deep), data.path()),
    );
    assert!(
        output.contains(&format!("refusing the tailscaled socket {deep}/organism-")),
        "{output}"
    );
    assert!(!Path::new(&deep).exists());
    assert!(fake.events().is_empty());
    assert!(api.keys().is_empty());
}

#[test]
fn refuses_a_socket_directory_that_is_not_private_before_taking_the_lease() {
    const LEASE: &str = "_organism/lease.json";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || tailnet(&fake, &api, runtime.path(), data.path());

    // Another user could rename a directory away in a runtime directory
    // they can write, so organismd puts none there.
    chmod(runtime.path(), 0o777);
    let output = refusal(&harness, &bucket, config());
    assert!(
        output.contains(&format!(
            "refusing the tailscaled socket directory {}/organism-",
            runtime.path().display()
        )),
        "{output}"
    );
    assert!(output.contains("mode 0777"), "{output}");
    assert_eq!(std::fs::read_dir(runtime.path()).unwrap().count(), 0);
    assert_eq!(bucket.get(LEASE), None);

    // In a sticky one, such as /tmp, only its owner can.
    chmod(runtime.path(), 0o1777);
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    let dir = socket_dir(runtime.path());
    assert_eq!(mode(&dir), 0o700);
    assert!(daemon.stop().success(), "{}", daemon.logs());
    let lease = bucket.get(LEASE);
    let spawns = fake.events_named("spawn").len();

    let refuses = |why: &str| {
        let output = refusal(&harness, &bucket, config());
        let named = format!(
            "refusing the tailscaled socket directory {}: {why}",
            dir.display()
        );
        assert!(output.contains(&named), "{output}");
        assert_eq!(bucket.get(LEASE), lease);
        assert_eq!(fake.events_named("spawn").len(), spawns);
    };
    for (open, printed) in [(0o755, "0755"), (0o710, "0710"), (0o500, "0500")] {
        chmod(&dir, open);
        refuses(&format!(
            "its mode is {printed}, but it must be private to its owner (0700)"
        ));
        assert_eq!(mode(&dir), open, "organismd leaves it as it is");
    }
    chmod(&dir, 0o700);
    std::fs::remove_dir_all(&dir).unwrap();
    let elsewhere = TempDir::new().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &dir).unwrap();
    refuses("it is not a directory");
}

#[test]
fn without_a_runtime_directory_the_socket_goes_under_the_state_directory() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    // Short, so the socket's path fits on macOS too.
    let state = TempDir::new_in("/tmp").unwrap();
    let data = TempDir::new().unwrap();
    let mut config = tailnet(&fake, &api, Path::new("unset"), data.path());
    config.env.retain(|(key, _)| key != "XDG_RUNTIME_DIR");
    config.env.push((
        "XDG_STATE_HOME".to_string(),
        state.path().display().to_string(),
    ));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);

    let dir = socket_dir(&state.path().join("organism/run"));
    assert_eq!(mode(&dir), 0o700);
    let spawn = &fake.events_named("spawn")[0];
    let socket = format!("--socket={}/tailscaled.sock", dir.display());
    assert!(
        (spawn["args"].as_array().unwrap().iter()).any(|arg| *arg == *socket),
        "{spawn}"
    );
}

#[test]
fn a_socket_directory_lost_while_running_is_made_private_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    let first = pid(&running(&daemon, None));

    // tailscaled would make the missing directory itself, open to everyone.
    std::fs::remove_dir_all(socket_dir(runtime.path())).unwrap();
    signal(first, libc::SIGKILL);
    wait_until("tailscaled to restart", RESTART_TIMEOUT, || {
        let tailscale = tailscale_status(&daemon);
        (tailscale["state"] == "Running" && tailscale["pid"] != first).then_some(())
    });
    assert_eq!(mode(&socket_dir(runtime.path())), 0o700);
}

#[test]
fn a_deep_data_directory_starts_cleanly() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let deep = data.path().join("d".repeat(60)).join("e".repeat(60));
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), &deep));
    running(&daemon, None);
}

#[test]
fn an_organism_without_tailscale_needs_no_tailscaled() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // PATH holds workerd and nothing else.
    let bin = TempDir::new().unwrap();
    std::os::unix::fs::symlink(harness::which("workerd"), bin.path().join("workerd")).unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            env: vec![("PATH".to_string(), bin.path().display().to_string())],
            ..DaemonConfig::default()
        },
    );
    assert_eq!(tailscale_status(&daemon)["enabled"], false);
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(!printed.contains("Tailscale"), "{printed}");

    // Without Tailscale a Worker's Service only reserves its name, and
    // stands nowhere.
    deploy(&daemon, "shop");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(own_service(&app), json!({}), "{app}");
}

/// The fake's MagicDNS suffix.
const SUFFIX: &str = "fake-tailnet.ts.net";

/// The services the fake advertises after its latest change.
fn advertised(fake: &FakeTailscaled) -> Vec<String> {
    fake.events_named("advertise")
        .last()
        .map(|event| {
            event["services"]
                .as_array()
                .unwrap()
                .iter()
                .map(|service| service.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn wait_advertised(fake: &FakeTailscaled, services: &[&str]) {
    wait_until(
        &format!("tailscaled to advertise {services:?}"),
        JOIN_TIMEOUT,
        || (advertised(fake) == services).then_some(()),
    );
}

/// The public port `daemon` reports for the App `name`'s Instance.
fn port(daemon: &Daemon, name: &str) -> u64 {
    let (status, body) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{body}");
    body["port"].as_u64().expect("the App's port")
}

/// The serve config that serves `apps`, each proxying to its Instance's public
/// port on loopback as `daemon` reports it.
fn serve_config(daemon: &Daemon, apps: &[&str]) -> Value {
    let services: serde_json::Map<String, Value> = apps
        .iter()
        .map(|app| {
            let target = format!("http://127.0.0.1:{}", port(daemon, app));
            (
                format!("svc:{app}"),
                json!({
                    "TCP": { "443": { "HTTPS": true } },
                    "Web": { format!("{app}.{SUFFIX}:443"): {
                        "Handlers": { "/": { "Proxy": target } }
                    } },
                }),
            )
        })
        .collect();
    json!({ "Services": services })
}

/// When the fake Tailscale API first defined `service`.
fn defined_at(api: &FakeTailscaleApi, service: &str) -> f64 {
    api.defines()
        .iter()
        .find(|(definition, _)| definition["name"] == service)
        .map(|(_, at)| *at)
        .unwrap_or_else(|| panic!("{service} was never defined"))
}

/// When the fake first served, then first advertised, `service`.
fn served_and_advertised_at(fake: &FakeTailscaled, service: &str) -> (f64, f64) {
    let first = |name: &str, holds: &dyn Fn(&Value) -> bool| {
        fake.events_named(name)
            .iter()
            .find(|event| holds(event))
            .and_then(|event| event["at"].as_f64())
            .unwrap_or_else(|| panic!("{service} never had a {name}"))
    };
    let served = first("serve-config", &|event| {
        event["config"]["Services"].get(service).is_some()
    });
    let advertised = first("advertise", &|event| {
        event["services"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == service)
    });
    (served, advertised)
}

#[test]
fn defines_serves_then_advertises_each_apps_service() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    let organism = daemon.request("GET", "/status", None).1["id"]
        .as_str()
        .unwrap()
        .to_string();

    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    let mut shop = api.service("svc:shop").unwrap();
    assert!(shop["addrs"].is_array(), "{shop}");
    shop.as_object_mut().unwrap().remove("addrs");
    assert_eq!(
        shop,
        json!({
            "name": "svc:shop",
            "comment": format!("organismd: Organism {organism}, App shop"),
            "ports": ["tcp:443"],
            "tags": ["tag:organism-svc"],
        })
    );
    let configs = fake.events_named("serve-config");
    assert_eq!(
        configs.last().unwrap()["config"],
        serve_config(&daemon, &["shop"])
    );
    let defined = defined_at(&api, "svc:shop");
    let (served, advertised_at) = served_and_advertised_at(&fake, "svc:shop");
    assert!(
        defined < served && served < advertised_at,
        "defined {defined}, served {served}, advertised {advertised_at}"
    );

    // A failed definition is retried, and the service is neither served
    // nor advertised before it exists.
    api.fail_defines(1);
    deploy(&daemon, "cart");
    wait_advertised(&fake, &["svc:cart", "svc:shop"]);
    assert!(daemon.logs().contains("fake services outage"));
    let defined = defined_at(&api, "svc:cart");
    let (served, advertised_at) = served_and_advertised_at(&fake, "svc:cart");
    assert!(
        defined < served && served < advertised_at,
        "defined {defined}, served {served}, advertised {advertised_at}"
    );
    assert_eq!(
        fake.events_named("serve-config").last().unwrap()["config"],
        serve_config(&daemon, &["cart", "shop"])
    );

    // A service of the App's name that organismd didn't define is left
    // alone, and never served or advertised.
    let theirs = json!({
        "name": "svc:taken",
        "comment": "someone else's",
        "ports": ["tcp:443"],
        "tags": ["tag:other"],
    });
    api.put_service(theirs.clone());
    deploy(&daemon, "taken");
    daemon.wait_for_log(
        "svc:taken exists and organismd didn't define it",
        JOIN_TIMEOUT,
    );
    assert_eq!(api.service("svc:taken").unwrap(), theirs);
    assert_eq!(advertised(&fake), ["svc:cart", "svc:shop"]);
    assert!(
        fake.events_named("serve-config")
            .iter()
            .all(|event| event["config"]["Services"].get("svc:taken").is_none())
    );
}

/// What the fake persists of its serving, in the node state of `data`.
fn serving_file(data: &Path) -> std::path::PathBuf {
    data.join("tailscale").join("fake-serving.json")
}

/// What the node whose state is in `data` serves and advertises now.
fn serving(data: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(serving_file(data)).unwrap()).unwrap()
}

/// Waits until the node whose state is in `data` advertises `services`,
/// returning what it serves.
fn wait_serving(data: &Path, services: &[&str]) -> Value {
    wait_until(
        &format!("the node to advertise {services:?}"),
        JOIN_TIMEOUT,
        || {
            let serving = std::fs::read_to_string(serving_file(data)).ok()?;
            let serving: Value = serde_json::from_str(&serving).ok()?;
            (serving["advertise"] == json!(services)).then(|| serving["config"].clone())
        },
    )
}

#[test]
fn a_restart_never_drops_a_restored_apps_service() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // Both daemons reach the bucket through one proxy: the Organism's id,
    // which the services' ownership marker names, derives from the endpoint.
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    deploy(&daemon, "shop");
    wait_serving(data.path(), &["svc:shop"]);
    let serving = std::fs::read_to_string(serving_file(data.path())).unwrap();
    daemon.stop();
    // A clean stop drains the services; a node that went down any other
    // way still serves them when it starts again.
    std::fs::write(serving_file(data.path()), serving).unwrap();

    // The restarted node, with its persisted state, is on the tailnet at
    // once; the Registry read stays held so restore can't publish shop yet.
    proxy.hold_matching("_organism/apps/shop.json");
    let spawns = fake.events_named("spawn").len();
    let daemon = harness.daemon_with(&bucket, config());
    wait_until("the Registry read to be held", JOIN_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    wait_until("tailscaled to start again", JOIN_TIMEOUT, || {
        (fake.events_named("spawn").len() > spawns).then_some(())
    });
    // Long enough for a reconcile of the not yet restored Apps to land.
    std::thread::sleep(Duration::from_secs(3));
    proxy.forward_held();
    daemon.wait_for_log("restored App shop", JOIN_TIMEOUT);
    running(&daemon, None);
    std::thread::sleep(Duration::from_secs(1));

    let pid = fake.events_named("spawn").last().unwrap()["pid"].clone();
    let since: Vec<Value> = fake
        .events()
        .into_iter()
        .filter(|event| event["pid"] == pid)
        .collect();
    // shop is never unserved or unadvertised on the way.
    for event in &since {
        match event["event"].as_str() {
            Some("advertise") => assert_eq!(event["services"], json!(["svc:shop"]), "{event}"),
            Some("serve-config") => {
                let services: Vec<&String> = event["config"]["Services"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect();
                assert_eq!(services, ["svc:shop"], "{event}");
            }
            _ => {}
        }
    }
    // Its Instance kept its port, which the service still proxies to.
    let expected = serve_config(&daemon, &["shop"]);
    wait_until("shop to proxy to its Instance", JOIN_TIMEOUT, || {
        (wait_serving(data.path(), &["svc:shop"]) == expected).then_some(())
    });
}

#[test]
fn every_start_serves_the_live_apps_and_nothing_else() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    // An App created before the Organism joined a tailnet.
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            ..DaemonConfig::default()
        },
    );
    deploy(&daemon, "shop");
    daemon.stop();

    // gets its service at the next start.
    let mut daemon =
        harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    wait_serving(data.path(), &["svc:shop"]);
    daemon.stop();

    // A restart serves and advertises the App again, and drops whatever
    // else the node served or advertised meanwhile, without a new key.
    let stray = json!({
        "config": {
            "TCP": { "80": { "HTTP": true }, "443": { "HTTPS": true } },
            "Services": { "svc:stray": { "TCP": { "443": { "HTTPS": true } } } },
        },
        "advertise": ["svc:stray"],
    });
    std::fs::write(serving_file(data.path()), stray.to_string()).unwrap();
    let mut daemon =
        harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    let config = wait_serving(data.path(), &["svc:shop"]);
    assert_eq!(config, serve_config(&daemon, &["shop"]));
    assert_eq!(serving(data.path())["closed"], true);
    assert_eq!(api.keys().len(), 1);
    daemon.stop();

    // A daemon on another host, a node of its own, takes the bucket over
    // and serves the App too.
    let other = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), other.path()));
    let config = wait_serving(other.path(), &["svc:shop"]);
    assert_eq!(config, serve_config(&daemon, &["shop"]));
    assert_eq!(api.keys().len(), 2);
}

#[test]
fn a_service_follows_its_nodes_port_and_stays_advertised_while_unhealthy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    wait_service(&daemon, "shop", "serving");

    // Status reports the service's approval apart from the Instance's health.
    let (_, status) = daemon.request("GET", "/status", None);
    let shop = &status["apps"][0];
    assert_eq!(own_service(shop)["state"], "serving", "{shop}");
    assert_eq!(shop["port"], shop["instances"][0]["publicPort"], "{shop}");
    assert_eq!(
        wait_serving(data.path(), &["svc:shop"]),
        serve_config(&daemon, &["shop"])
    );

    // The Instance restarting on a new port moves the Serve target in place,
    // without redefining, unserving or unadvertising the service.
    let defines = api.defines().len();
    let advertises = fake.events_named("advertise").len();
    let configs = fake.events_named("serve-config").len();
    let first = shop["instances"][0].clone();
    let taken = first["publicPort"].as_u64().unwrap();
    // Another process takes the port while the Instance is down, before the
    // crash backoff restarts it. workerd binds `--listen` as it starts, so the
    // port frees only once the Instance is gone.
    signal(first["pid"].as_u64().unwrap() as u32, libc::SIGKILL);
    let _squatter = wait_until(
        "the killed Instance to free its port",
        RESTART_TIMEOUT,
        || std::net::TcpListener::bind(("127.0.0.1", taken as u16)).ok(),
    );
    let moved = wait_until(
        "the Instance to restart on a new port",
        RESTART_TIMEOUT,
        || {
            let (_, app) = daemon.request("GET", "/apps/shop", None);
            let node = &app["instances"][0];
            (node["pid"] != first["pid"] && node["running"] == true).then(|| port(&daemon, "shop"))
        },
    );
    assert_ne!(moved, taken);
    let expected = serve_config(&daemon, &["shop"]);
    wait_until(
        "shop to proxy to its Instance's new port",
        JOIN_TIMEOUT,
        || (wait_serving(data.path(), &["svc:shop"]) == expected).then_some(()),
    );
    assert_eq!(api.defines().len(), defines, "{:?}", api.defines());
    for event in &fake.events_named("advertise")[advertises..] {
        assert_eq!(event["services"], json!(["svc:shop"]), "{event}");
    }
    for event in &fake.events_named("serve-config")[configs..] {
        let services: Vec<&String> = event["config"]["Services"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(services, ["svc:shop"], "{event}");
    }
    assert_eq!(advertised(&fake), ["svc:shop"]);
}

#[test]
fn a_roll_swaps_the_serve_target_while_the_service_stays_advertised() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    wait_service(&daemon, "shop", "serving");
    let before = serve_config(&daemon, &["shop"]);
    assert_eq!(wait_serving(data.path(), &["svc:shop"]), before);
    let old = port(&daemon, "shop");
    let old_pid = daemon.request("GET", "/apps/shop", None).1["instances"][0]["pid"]
        .as_u64()
        .unwrap() as u32;
    let defines = api.defines().len();
    let advertises = fake.events_named("advertise").len();

    // A changed config Rolls the App onto an Instance of the next generation and
    // port; Serve's target moves in place, and the old Instance hands off only
    // after that.
    let (status, rolled) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    let nodes = rolled["instances"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{rolled}");
    assert_eq!(nodes[0]["generation"], 1, "{rolled}");
    assert_ne!(rolled["port"], old, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
    let after = serve_config(&daemon, &["shop"]);
    assert_ne!(after, before);
    assert_eq!(wait_serving(data.path(), &["svc:shop"]), after);
    assert_eq!(api.defines().len(), defines);
    for event in &fake.events_named("advertise")[advertises..] {
        assert_eq!(event["services"], json!(["svc:shop"]), "{event}");
    }
    // Serve proxies to the new port before the old Instance stops (the
    // Roll waits on `Tailscaled::unserved`), and the old Instance is gone.
    wait_until("the old Instance to stop", JOIN_TIMEOUT, || {
        (!harness::process_alive(old_pid)).then_some(())
    });
}

#[test]
fn commit_roll_waits_for_an_old_serve_write_already_in_flight() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);

    let delay = data.path().join("tailscale/fake-serve-config-delay-ms");
    std::fs::write(&delay, "6500").unwrap();
    deploy(&daemon, "shop");
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let old_pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let initial = serve_config(&daemon, &["shop"]);
    wait_until(
        "the first Serve write to be in flight",
        JOIN_TIMEOUT,
        || {
            fake.events_named("serve-config-pending")
                .iter()
                .any(|event| event["config"] == initial)
                .then_some(())
        },
    );
    // Only the already-in-flight write should be delayed, not the replacement.
    std::fs::write(&delay, "0").unwrap();

    thread::scope(|scope| {
        let roll = scope.spawn(|| commit_served(&daemon, "shop", worker("updated")));
        wait_until(
            "the Roll to acknowledge generation one",
            JOIN_TIMEOUT,
            || {
                let (_, app) = daemon.request("GET", "/apps/shop", None);
                (app["instances"][0]["generation"] == 1).then_some(())
            },
        );
        thread::sleep(Duration::from_secs(3));
        assert!(
            process_alive(old_pid),
            "the first Serve write is still pending"
        );
        assert!(
            !fake
                .events_named("serve-config")
                .iter()
                .any(|event| event["config"] == initial)
        );
        roll.join().unwrap();
    });
    assert!(!process_alive(old_pid));
    let after = serve_config(&daemon, &["shop"]);
    assert_ne!(after, initial);
    assert_eq!(wait_serving(data.path(), &["svc:shop"]), after);
}

#[test]
fn serve_answers_every_request_across_a_rolls_swap() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_service(&daemon, "shop", "serving");
    wait_serving(data.path(), &["svc:shop"]);
    let old = format!("http://127.0.0.1:{}", port(&daemon, "shop"));
    let old_pid = daemon.request("GET", "/apps/shop", None).1["instances"][0]["pid"]
        .as_u64()
        .unwrap() as u32;
    let serve = serve_port(data.path());
    assert_eq!(through_serve(serve, "shop").0, 200);
    // A slow serve-config write holds Serve on the old Instance for a while
    // after the new one serves, which the Roll must wait out before it
    // stops the old Instance.
    std::fs::write(
        data.path().join("tailscale/fake-serve-config-delay-ms"),
        "1500",
    )
    .unwrap();

    // Requests through Serve, each on its own connection, run from before
    // the Roll until after the old Instance's Handoff, so they cross both the
    // swap of Serve's target and the old Instance's stop.
    let done = AtomicBool::new(false);
    let (rolled, answers) = thread::scope(|scope| {
        let requests = scope.spawn(|| {
            let mut answers = Vec::new();
            while !done.load(Ordering::SeqCst) {
                answers.push(through_serve(serve, "shop"));
                thread::sleep(Duration::from_millis(10));
            }
            answers
        });
        thread::sleep(Duration::from_millis(500));
        let rolled = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 192 })));
        wait_until("the old Instance to stop", JOIN_TIMEOUT, || {
            (!harness::process_alive(old_pid)).then_some(())
        });
        thread::sleep(Duration::from_millis(500));
        done.store(true, Ordering::SeqCst);
        (rolled, requests.join().unwrap())
    });
    let (status, rolled) = rolled;
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    let new = format!("http://127.0.0.1:{}", rolled["port"]);
    assert_ne!(new, old);

    let failed: Vec<_> = answers
        .iter()
        .filter(|(status, _, _)| *status != 200)
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} requests failed: {failed:?}",
        failed.len(),
        answers.len()
    );
    for (_, body, _) in &answers {
        assert_eq!(body, &format!("shop shop.{SUFFIX}"));
    }
    // Serve proxied to the old Instance, then to the new one, never back.
    let targets: Vec<&str> = answers
        .iter()
        .map(|(_, _, target)| target.as_str())
        .collect();
    let swapped = targets
        .iter()
        .position(|target| *target != old)
        .unwrap_or_else(|| panic!("Serve never left {old}: {targets:?}"));
    assert!(swapped > 0, "Serve never proxied to {old}: {targets:?}");
    assert!(
        targets[swapped..].iter().all(|target| *target == new),
        "{targets:?}"
    );
}

/// The loopback port the fake `tailscaled` whose state is in `data` serves
/// its Services on.
fn serve_port(data: &Path) -> u16 {
    wait_until("the fake's Serve listener", JOIN_TIMEOUT, || {
        let proxy = std::fs::read_to_string(data.join("tailscale").join("fake-proxy.json")).ok()?;
        serde_json::from_str::<Value>(&proxy).ok()?["port"]
            .as_u64()
            .map(|port| port as u16)
    })
}

/// Sends `GET /` for the App `name`'s Service through the fake's Serve on
/// `port`, on a connection of its own, and returns the status, the body, and the target Serve proxied it to, or 0
/// and the error when the request failed.
fn through_serve(port: u16, name: &str) -> (u16, String, String) {
    match try_http_get(
        &format!("127.0.0.1:{port}"),
        &format!("{name}.{SUFFIX}"),
        "/",
        Some(JOIN_TIMEOUT),
    ) {
        Ok(response) => {
            let target = response
                .header("fake-serve-proxy")
                .unwrap_or_default()
                .to_string();
            (response.status, response.body, target)
        }
        Err(error) => (0, error.to_string(), String::new()),
    }
}

/// A Worker answering with `name` and the Host it saw, and echoing on a
/// WebSocket.
fn worker(name: &str) -> Value {
    let module = format!(
        r#"
export default {{
  async fetch(request) {{
    if (request.headers.get("Upgrade")?.toLowerCase() === "websocket") {{
      const pair = new WebSocketPair();
      pair[1].accept();
      pair[1].addEventListener("message", (event) => pair[1].send(`{name}: ${{event.data}}`));
      return new Response(null, {{ status: 101, webSocket: pair[0] }});
    }}
    return new Response(`{name} ${{request.headers.get("Host")}}`);
  }},
}};
"#
    );
    json!({
        "module": { "name": "worker.js", "content": module },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// Commits the App `name` the Worker `artifact` under the App's name, with
/// a Tailscale Service of its own, and returns organismd's answer.
fn commit_served(daemon: &Daemon, name: &str, artifact: Value) -> Value {
    let id = daemon.stage(artifact);
    let request = json!({ "workers": [exposed(&id, name, json!({}))], "defaultScript": name });
    let (status, body) = daemon.request("POST", &format!("/apps/{name}/commit"), Some(request));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    body
}

/// Creates the App `name` and Commits it `worker(name)`, served on its own
/// Tailscale Service.
fn deploy(daemon: &Daemon, name: &str) {
    daemon.create_app(name);
    commit_served(daemon, name, worker(name));
}

#[test]
fn each_service_proxies_to_its_own_apps_instance() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);

    deploy(&daemon, "shop");
    deploy(&daemon, "evil");
    wait_advertised(&fake, &["svc:evil", "svc:shop"]);
    let expected = serve_config(&daemon, &["evil", "shop"]);
    wait_until(
        "each service to proxy to its Instance",
        JOIN_TIMEOUT,
        || {
            (fake
                .events_named("serve-config")
                .last()
                .map(|event| &event["config"])
                == Some(&expected))
            .then_some(())
        },
    );

    // The fake doesn't carry traffic, so each App is reached where its
    // service proxies: its own Instance, and never another App's.
    let target = |app: &str| {
        expected["Services"][format!("svc:{app}")]["Web"][format!("{app}.{SUFFIX}:443")]["Handlers"]
            ["/"]["Proxy"]
            .as_str()
            .unwrap()
            .strip_prefix("http://")
            .unwrap()
            .to_string()
    };
    for app in ["shop", "evil"] {
        let address = target(app);
        assert_eq!(address, daemon.app_address(app));
        let body = wait_until(&format!("{app} to answer"), JOIN_TIMEOUT, || {
            let (status, body) = harness::http_get(&address, "/");
            (status == 200).then_some(body)
        });
        assert_eq!(body, format!("{app} {address}"));
    }

    // WebSockets too.
    let shop = target("shop");
    let stream = std::net::TcpStream::connect(&shop).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let request = tungstenite::http::Request::builder()
        .uri(format!("ws://{shop}/"))
        .header("Host", &shop)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .unwrap();
    let (mut socket, response) = tungstenite::client(request, stream).expect("upgrade");
    assert_eq!(response.status(), 101);
    socket.send(tungstenite::Message::text("hi")).unwrap();
    let answer = loop {
        match socket.read().expect("read the answer") {
            tungstenite::Message::Text(text) => break text.to_string(),
            tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_) => {}
            other => panic!("expected a text answer, got {other:?}"),
        }
    };
    assert_eq!(answer, "shop: hi");
}

/// A router sending a request whose Host starts with `greeter.` to the
/// Worker `greeter`, and every other request to the primary Worker `api`.
/// One Worker of a Commit of `workers`, with its own Service when
/// `service` is set.
fn exposed(artifact: &str, script: &str, service: Value) -> Value {
    json!({ "artifact": artifact, "script": script, "service": service, "public": null })
}

#[test]
fn each_worker_with_a_service_gets_its_own_and_unnamed_hosts_reach_the_default_script() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "blog");
    deploy(&daemon, "shop");

    let greeter = daemon.stage(worker("greeter"));
    let api_worker = daemon.stage(worker("api"));
    let commit = |app: &str, workers: Value| {
        let request = json!({ "workers": workers, "defaultScript": "api" });
        daemon.request("POST", &format!("/apps/{app}/commit"), Some(request))
    };
    let (status, body) = commit(
        "shop",
        json!([
            exposed(&greeter, "greeter", json!({ "tags": ["tag:greeter"] })),
            exposed(&api_worker, "api", json!({})),
        ]),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());

    // Each Worker with a Service gets its own, with its own tags, reaching
    // it through the App's one Instance; the Service of shop's first Worker,
    // which this Commit drops, goes, and blog's stays.
    wait_advertised(&fake, &["svc:api", "svc:blog", "svc:greeter"]);
    assert_eq!(service_tags(&api, "svc:greeter"), json!(["tag:greeter"]));
    assert_eq!(service_tags(&api, "svc:api"), json!(["tag:organism-svc"]));
    let serve = serve_port(data.path());
    for label in ["greeter", "api"] {
        let (status, body, _) = through_serve(serve, label);
        assert_eq!(
            (status, body),
            (200, format!("{label} {label}.{SUFFIX}")),
            "{label}"
        );
    }
    let organism = organism_id(&daemon);
    assert_eq!(
        api.service("svc:greeter").unwrap()["comment"],
        format!("organismd: Organism {organism}, App shop, Worker Service greeter")
    );
    // A Host naming no Worker reaches the default script.
    let other = try_http_get(
        &daemon.app_address("shop"),
        "other.test",
        "/",
        Some(JOIN_TIMEOUT),
    );
    assert_eq!(other.unwrap().body, "api other.test");

    // The App's view reports each Worker's Service.
    let shop = wait_until("greeter's Service to serve", JOIN_TIMEOUT, || {
        let (_, shop) = daemon.request("GET", "/apps/shop", None);
        (shop["workers"][0]["service"]["state"] == "serving").then_some(shop)
    });
    assert_eq!(shop["defaultScript"], "api", "{shop}");
    let service = &shop["workers"][0]["service"];
    assert_eq!(service["service"], "svc:greeter", "{shop}");
    assert_eq!(service["url"], format!("https://greeter.{SUFFIX}"));
    assert_eq!(service["tags"], json!(["tag:greeter"]));
    assert_eq!(shop["workers"][1]["service"]["service"], "svc:api");
    assert!(shop["workers"][2].get("service").is_none(), "{shop}");
    // So do status and organismctl.
    let (_, status) = daemon.request("GET", "/status", None);
    let listed = (status["apps"].as_array().unwrap().iter())
        .find(|app| app["name"] == "shop")
        .unwrap();
    assert_eq!(listed["workers"], shop["workers"], "{status}");
    for args in [&["status"][..], &["app", "show", "shop"]] {
        let output = daemon.organismctl(args);
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{printed}");
        for service in ["svc:api", "svc:greeter"] {
            assert!(printed.contains(service), "{args:?}: {printed}");
        }
    }

    // A Service name is unique across the Organism's Apps and Services,
    // and its tags are checked as an App's are.
    for (app, workers, code, error) in [
        (
            "blog",
            json!([exposed(&api_worker, "api", json!({}))]),
            409,
            "svc:api, which is already App shop's",
        ),
        (
            "shop",
            json!([exposed(&api_worker, "blog", json!({}))]),
            400,
            "defaultScript: api names no Worker",
        ),
        (
            "shop",
            json!([
                exposed(&greeter, "greeter", Value::Null),
                exposed(&greeter, "blog", json!({})),
                exposed(&api_worker, "api", json!({})),
            ]),
            409,
            "svc:blog, which is already App blog's",
        ),
        (
            "shop",
            json!([exposed(&api_worker, "api", json!({ "tags": ["api"] }))]),
            400,
            "workers[0].service.tags: ",
        ),
    ] {
        let (status, body) = commit(app, workers.clone());
        assert_eq!(status, code, "{workers} -> {body}");
        let message = body["error"].as_str().unwrap_or_default();
        assert!(message.contains(error), "{workers} -> {body}");
    }
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "greeter" })));
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("svc:greeter"), "{body}");

    // A Worker that drops its Service has it deleted; deleting the App
    // deletes the rest.
    let (status, body) = commit(
        "shop",
        json!([
            exposed(&greeter, "greeter", Value::Null),
            exposed(&api_worker, "api", json!({})),
        ]),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    wait_advertised(&fake, &["svc:api", "svc:blog"]);
    wait_until("the dropped Service's deletion", JOIN_TIMEOUT, || {
        api.service("svc:greeter").is_none().then_some(())
    });
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert_eq!(advertised(&fake), ["svc:blog"]);
    assert!(api.service("svc:api").is_none());
}

/// The tags `service` was last defined with.
fn service_tags(api: &FakeTailscaleApi, service: &str) -> Value {
    api.service(service)
        .unwrap_or_else(|| panic!("{service} was never defined"))["tags"]
        .clone()
}

fn wait_service_tags(api: &FakeTailscaleApi, service: &str, tags: Value) {
    wait_until(
        &format!("{service} to be defined with {tags}"),
        JOIN_TIMEOUT,
        || {
            (api.service(service).map(|service| service["tags"].clone()) == Some(tags.clone()))
                .then_some(())
        },
    );
}

/// Commits the App `name` its `worker(name)` again, with the Service tags
/// `tags`.
fn commit_tagged(daemon: &Daemon, name: &str, tags: Value) {
    let id = daemon.stage(worker(name));
    let request = json!({
        "workers": [exposed(&id, name, json!({ "tags": tags }))],
        "defaultScript": name,
    });
    let (status, body) = daemon.request("POST", &format!("/apps/{name}/commit"), Some(request));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

/// Waits until the fake serves exactly the Services of `apps`.
fn wait_served(daemon: &Daemon, data: &Path, apps: &[&str]) {
    wait_until(&format!("Serve to hold {apps:?}"), JOIN_TIMEOUT, || {
        let serving = std::fs::read_to_string(serving_file(data)).ok()?;
        let serving: Value = serde_json::from_str(&serving).ok()?;
        (serving["config"] == serve_config(daemon, apps)).then_some(())
    });
}

#[test]
fn a_service_whose_tags_cannot_change_is_withdrawn_until_they_do() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "shop");
    deploy(&daemon, "cart");
    wait_advertised(&fake, &["svc:cart", "svc:shop"]);
    let serve = serve_port(data.path());

    // The Commit succeeds, but its App is no longer reachable under the
    // old tags, and status says why; other Apps stay.
    api.fail_defines(usize::MAX);
    commit_tagged(&daemon, "shop", json!(["tag:narrow"]));
    wait_advertised(&fake, &["svc:cart"]);
    wait_served(&daemon, data.path(), &["cart"]);
    assert_eq!(through_serve(serve, "shop").0, 502);
    assert_eq!(through_serve(serve, "cart").0, 200);
    let failed = wait_service(&daemon, "shop", "error");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("fake services outage"),
        "{failed}"
    );
    assert_eq!(service_tags(&api, "svc:shop"), json!(["tag:organism-svc"]));

    // It is served again once the tags apply.
    api.fail_defines(0);
    wait_advertised(&fake, &["svc:cart", "svc:shop"]);
    wait_served(&daemon, data.path(), &["cart", "shop"]);
    assert_eq!(service_tags(&api, "svc:shop"), json!(["tag:narrow"]));
    assert_eq!(through_serve(serve, "shop").0, 200);
    wait_service(&daemon, "shop", "serving");
}

#[test]
fn old_tags_restored_after_an_uncertain_change_are_applied_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);

    // The new tags take effect, but organismd never hears so.
    api.fail_define_answers(usize::MAX);
    commit_tagged(&daemon, "shop", json!(["tag:broad"]));
    wait_service_tags(&api, "svc:shop", json!(["tag:broad"]));
    wait_advertised(&fake, &[]);

    // Going back to the old tags writes them again.
    commit_tagged(&daemon, "shop", json!(["tag:organism-svc"]));
    wait_service_tags(&api, "svc:shop", json!(["tag:organism-svc"]));
    assert_eq!(advertised(&fake), Vec::<String>::new());

    api.fail_define_answers(0);
    wait_advertised(&fake, &["svc:shop"]);
    wait_service(&daemon, "shop", "serving");
}

#[test]
fn a_workers_own_tags_define_its_service() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let mut daemon = harness.daemon_with(&bucket, config());

    // A Worker naming its own tags gets exactly those; one naming none
    // gets the default service tags.
    daemon.create_app("shop");
    let shop = daemon.stage(worker("shop"));
    let tagged = |tags: Value| {
        let request = json!({
            "workers": [exposed(&shop, "shop", json!({ "tags": tags }))],
            "defaultScript": "shop",
        });
        daemon.request("POST", "/apps/shop/commit", Some(request))
    };
    let (status, body) = tagged(json!(["tag:shop", "tag:web", "tag:shop"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    deploy(&daemon, "cart");
    wait_advertised(&fake, &["svc:cart", "svc:shop"]);
    assert_eq!(
        service_tags(&api, "svc:shop"),
        json!(["tag:shop", "tag:web"])
    );
    assert_eq!(service_tags(&api, "svc:cart"), json!(["tag:organism-svc"]));
    assert_eq!(
        service(&daemon, "shop")["tags"],
        json!(["tag:shop", "tag:web"])
    );
    assert!(service(&daemon, "cart").get("tags").is_none());

    let output = daemon.organismctl(&["app", "show", "shop"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{printed}");
    assert!(
        printed
            .lines()
            .any(|line| line.starts_with("SERVICE TAGS") && line.ends_with("tag:shop,tag:web")),
        "{printed}"
    );

    // Changing the tags redefines the service in place, and it stays served
    // and advertised.
    let nodes = |daemon: &Daemon| daemon.request("GET", "/apps/shop", None).1["instances"].clone();
    let before = nodes(&daemon);
    let (status, body) = tagged(json!(["tag:shop-v2"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_service_tags(&api, "svc:shop", json!(["tag:shop-v2"]));
    let after = nodes(&daemon);
    // A Commit Rolls the App onto a new Instance even when only the tags
    // changed; the service itself stays advertised throughout.
    assert_ne!(after[0]["pid"], before[0]["pid"], "{before}\n{after}");
    assert_eq!(advertised(&fake), ["svc:cart", "svc:shop"]);
    assert_eq!(
        fake.events_named("serve-config").last().unwrap()["config"],
        serve_config(&daemon, &["cart", "shop"])
    );

    // A malformed tag is refused, naming it, and changes nothing.
    for (tags, named) in [
        (json!(["shop"]), "\\\"shop\\\""),
        (json!(["tag:"]), "\\\"tag:\\\""),
    ] {
        let (status, body) = tagged(tags);
        assert_eq!(status, 400, "{body}");
        assert!(
            body.to_string().contains("workers[0].service.tags"),
            "{body}"
        );
        assert!(body.to_string().contains(named), "{body}");
    }

    // A service takes 16 tags and no more.
    let tags: Vec<String> = (0..17).map(|tag| format!("tag:shop-{tag}")).collect();
    let (status, body) = tagged(json!(tags));
    assert_eq!(status, 400, "{body}");
    let limit = "workers[0].service.tags: a Service takes at most 16 tags, not 17";
    assert_eq!(body["error"], limit);
    let (status, body) = tagged(json!(tags[..16]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_service_tags(&api, "svc:shop", json!(tags[..16]));
    let (status, body) = tagged(json!(["tag:shop-v2"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_service_tags(&api, "svc:shop", json!(["tag:shop-v2"]));

    // The tags persist in the Registry, so a restart defines the service
    // with them again.
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(
        record["deployed"]["workers"][0]["service"],
        json!({ "tags": ["tag:shop-v2"] })
    );
    daemon.stop();
    let defines = api.defines().len();
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("restored App shop", JOIN_TIMEOUT);
    wait_until("both services to be defined again", JOIN_TIMEOUT, || {
        (api.defines().len() >= defines + 2).then_some(())
    });
    assert_eq!(service_tags(&api, "svc:shop"), json!(["tag:shop-v2"]));
    assert_eq!(service(&daemon, "shop")["tags"], json!(["tag:shop-v2"]));

    // A Worker that names none returns its service to the default tags.
    let request = json!({
        "workers": [exposed(&shop, "shop", json!({}))],
        "defaultScript": "shop",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 200, "{body}");
    wait_service_tags(&api, "svc:shop", json!(["tag:organism-svc"]));
    assert!(service(&daemon, "shop").get("tags").is_none());
    daemon.stop();
}

#[test]
fn a_legacy_record_keeps_its_exposure_until_its_first_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    daemon.stop();

    // A record from before per-Worker exposure: the App sets its own
    // Service's tags and a Worker Service, and its last Commit named no
    // default script, its one Worker a bare Artifact id.
    let key = "_organism/apps/shop.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    record["app"]["tailscale"] = json!({ "tags": ["tag:legacy"] });
    record["app"]["workerServices"] = json!(["greeter"]);
    let deployed = &mut record["deployed"];
    deployed.as_object_mut().unwrap().remove("defaultScript");
    deployed["workers"][0] = deployed["workers"][0]["artifact"].clone();
    bucket.put(key, &record.to_string());

    // It restores and stays exposed as it was.
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("restored App shop", JOIN_TIMEOUT);
    wait_advertised(&fake, &["svc:greeter", "svc:shop"]);
    wait_service_tags(&api, "svc:shop", json!(["tag:legacy"]));
    let serve = serve_port(data.path());
    let answer = wait_until("shop to answer through its Service", JOIN_TIMEOUT, || {
        let (status, body, _) = through_serve(serve, "shop");
        (status == 200).then_some(body)
    });
    assert_eq!(answer, format!("shop shop.{SUFFIX}"));
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    for field in ["tailscale", "public", "workerServices"] {
        assert!(shop.get(field).is_none(), "{shop}");
    }

    // Its first Commit exposes it as its Workers say, and drops the legacy
    // settings from the record.
    commit_served(&daemon, "shop", worker("shop"));
    wait_advertised(&fake, &["svc:shop"]);
    wait_service_tags(&api, "svc:shop", json!(["tag:organism-svc"]));
    daemon.stop();

    // With App machines on it restores just so, and its first Commit gives it
    // one.
    let committed = bucket.get(key).unwrap();
    let mut legacy: Value = serde_json::from_str(&committed).unwrap();
    for field in ["app", "deployed"] {
        legacy[field] = record[field].clone();
    }
    bucket.put(key, &legacy.to_string());
    let mut daemon = harness.daemon_with(&bucket, app_machines(config()));
    daemon.wait_for_log("restored App shop", JOIN_TIMEOUT);
    wait_advertised(&fake, &["svc:greeter", "svc:shop"]);
    assert_eq!(machine_view(&daemon, "shop"), Value::Null);
    commit_served(&daemon, "shop", worker("shop"));
    wait_machine(&daemon, "shop", "serving");
    wait_advertised(&fake, &[]);
    assert!(api.service("svc:shop").is_none());
    assert_eq!(recorded_machine(&bucket, "shop"), json!({ "name": "shop" }));
    daemon.stop();
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    for field in ["tailscale", "public", "workerServices"] {
        assert!(record["app"].get(field).is_none(), "{record}");
    }
    assert_eq!(record["deployed"]["defaultScript"], "shop", "{record}");
}

#[test]
fn service_tags_need_tailscale() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let shop = daemon.stage(worker("shop"));
    let request = json!({
        "workers": [exposed(&shop, "shop", json!({ "tags": ["tag:shop"] }))],
        "defaultScript": "shop",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string().contains("Tailscale is not enabled"),
        "{body}"
    );
    let workers = [("shop", None)];
    let (status, body) = commit_tags(&daemon, "shop", &workers, json!(["tag:shop"]));
    assert_eq!(status, 400, "{body}");
    assert!(
        (body.to_string()).contains("appTags: Tailscale is not enabled"),
        "{body}"
    );
}

/// The Organism's id, which each service's ownership marker names.
fn organism_id(daemon: &Daemon) -> String {
    daemon.request("GET", "/status", None).1["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Waits until the App `name` is gone.
fn wait_deleted(daemon: &Daemon, name: &str) {
    wait_until(&format!("App {name} to be deleted"), JOIN_TIMEOUT, || {
        (daemon.request("GET", &format!("/apps/{name}"), None).0 == 404).then_some(())
    });
}

#[test]
fn deleting_an_app_deletes_its_service() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);

    // A Replacement: the new App is created before Alchemy deletes the old
    // one.
    deploy(&daemon, "shop-old");
    deploy(&daemon, "shop-new");
    wait_advertised(&fake, &["svc:shop-new", "svc:shop-old"]);
    let replacement = api.service("svc:shop-new").unwrap();

    let (status, body) = daemon.request("DELETE", "/apps/shop-old", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    // Unadvertised and unserved before its definition went, all before
    // the DELETE answered.
    assert_eq!(api.deletes(), ["svc:shop-old"]);
    assert!(api.service("svc:shop-old").is_none());
    assert_eq!(advertised(&fake), ["svc:shop-new"]);
    assert_eq!(
        fake.events_named("serve-config").last().unwrap()["config"],
        serve_config(&daemon, &["shop-new"])
    );
    // The new App's service is untouched.
    assert_eq!(api.service("svc:shop-new").unwrap(), replacement);

    // A service of the App's name that organismd didn't define is left in
    // place, and the App is still deleted.
    let theirs = json!({
        "name": "svc:taken",
        "comment": "someone else's",
        "ports": ["tcp:443"],
        "tags": ["tag:other"],
    });
    api.put_service(theirs.clone());
    deploy(&daemon, "taken");
    daemon.wait_for_log(
        "svc:taken exists and organismd didn't define it",
        JOIN_TIMEOUT,
    );
    let (status, body) = daemon.request("DELETE", "/apps/taken", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert_eq!(api.service("svc:taken").unwrap(), theirs);

    // One already gone counts as deleted.
    deploy(&daemon, "gone");
    wait_advertised(&fake, &["svc:gone", "svc:shop-new"]);
    let organism = organism_id(&daemon);
    assert_eq!(
        api.service("svc:gone").unwrap()["comment"],
        format!("organismd: Organism {organism}, App gone")
    );
    api.remove_service("svc:gone");
    let (status, body) = daemon.request("DELETE", "/apps/gone", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert_eq!(api.deletes(), ["svc:shop-old"]);
    assert_eq!(advertised(&fake), ["svc:shop-new"]);
}

#[test]
fn a_failed_service_deletion_is_retried_with_the_apps_cleanup() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // Both daemons reach the bucket through one proxy: the Organism's id,
    // which the services' ownership marker names, derives from the endpoint.
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    let address = daemon.app_address("shop");
    wait_until("shop's Instance to answer", JOIN_TIMEOUT, || {
        (harness::http_get(&address, "/").0 == 200).then_some(())
    });

    // The first deletion fails: the App stays deleting, with the cause as
    // its cleanup error, its service is no longer advertised, and the retry
    // deletes the service and finishes the delete.
    api.fail_deletes(1);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    assert!(body.to_string().contains("fake deletion outage"), "{body}");
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    if status == 200 {
        assert_eq!(app["deleting"], true, "{app}");
    }
    assert_eq!(advertised(&fake), Vec::<String>::new());
    wait_deleted(&daemon, "shop");
    assert_eq!(api.deletes(), ["svc:shop"]);
    assert!(api.service("svc:shop").is_none());

    // A deletion still failing when organismd stops is retried after it
    // starts again.
    deploy(&daemon, "cart");
    wait_advertised(&fake, &["svc:cart"]);
    api.fail_deletes(usize::MAX);
    let (status, body) = daemon.request("DELETE", "/apps/cart", None);
    assert_eq!(status, 500, "{body}");
    let (status, app) = daemon.request("GET", "/apps/cart", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(app["deleting"], true, "{app}");
    assert!(
        app["cleanupError"]
            .as_str()
            .is_some_and(|error| error.contains("delete Tailscale Service svc:cart")
                && error.contains("fake deletion outage")),
        "{app}"
    );
    daemon.stop();
    assert!(api.service("svc:cart").is_some());

    api.fail_deletes(0);
    let daemon = harness.daemon_with(&bucket, config());
    wait_deleted(&daemon, "cart");
    assert_eq!(api.deletes(), ["svc:shop", "svc:cart"]);
    assert!(api.service("svc:cart").is_none());
}

#[test]
fn a_clean_stop_drains_the_services_and_keeps_their_definitions() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    deploy(&daemon, "shop");
    deploy(&daemon, "cart");
    wait_serving(data.path(), &["svc:cart", "svc:shop"]);
    let addrs = |service: &str| api.service(service).unwrap()["addrs"].clone();
    let (shop, cart) = (addrs("svc:shop"), addrs("svc:cart"));
    daemon.stop();

    // Nothing served or advertised, every definition kept, and the node's
    // ports still closed for the next start.
    assert_eq!(
        serving(data.path()),
        json!({ "config": {}, "closed": true, "shieldsUp": false, "advertise": [] })
    );
    assert!(api.deletes().is_empty());
    let pid = fake.events_named("spawn").last().unwrap()["pid"].clone();
    let drained = fake
        .events()
        .into_iter()
        .rev()
        .find(|event| event["pid"] == pid && event["event"] == "advertise")
        .unwrap();
    assert_eq!(drained["services"], json!([]));

    // The next start serves them again at the same addresses.
    let daemon = harness.daemon_with(&bucket, config());
    let served = wait_serving(data.path(), &["svc:cart", "svc:shop"]);
    assert_eq!(served, serve_config(&daemon, &["cart", "shop"]));
    assert_eq!(addrs("svc:shop"), shop);
    assert_eq!(addrs("svc:cart"), cart);
}

/// A Worker that holds every request but `/fast` and `/started` for
/// `SLOW_REQUEST_MS`, so a drain finds one in flight.
fn gated_worker() -> Value {
    // A Worker can't fetch loopback addresses, so the slow request holds for
    // a fixed time instead of waiting on a listener; `/started` counts the
    // slow requests the Instance accepted.
    let module = format!(
        r#"
let started = 0;
export default {{
  async fetch(request) {{
    const path = new URL(request.url).pathname;
    if (path === "/fast") {{
      return new Response("fast");
    }}
    if (path === "/started") {{
      return new Response(String(started));
    }}
    started += 1;
    await new Promise((resolve) => setTimeout(resolve, {hold}));
    return new Response("finished");
  }},
}};
"#,
        hold = SLOW_REQUEST_MS
    );
    json!({
        "module": { "name": "worker.js", "content": module },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// How long a slow request stays in flight: within the 0.9 * stopTimeoutMs
/// (1800 ms) that workerd waits for connections after SIGTERM.
const SLOW_REQUEST_MS: u64 = 1500;

/// Sends a request straight to the App `name`'s Instance on its public port,
/// the address its Serve config proxies to, returns once the Instance has accepted it, and the thread
/// answers its status, its body, and
/// when the answer ended, in Unix milliseconds like the fake's `at`.
fn request_in_flight(daemon: &Daemon, name: &str) -> thread::JoinHandle<(u16, String, f64)> {
    let address = format!("127.0.0.1:{}", port(daemon, name));
    let host = format!("{name}.{SUFFIX}");
    let request = thread::spawn(move || {
        let stream = std::net::TcpStream::connect(address).expect("connect to the Instance");
        send(stream, &host, "/")
    });
    // The Worker counts the slow requests it accepted; Worker console output
    // isn't captured (INFRA-483).
    let address = format!("127.0.0.1:{}", port(daemon, name));
    wait_until(
        "the Instance to accept the slow request",
        JOIN_TIMEOUT,
        || {
            let answer = try_http_get(&address, &host_of(name), "/started", Some(JOIN_TIMEOUT));
            answer.ok().filter(|answer| answer.body == "1").map(drop)
        },
    );
    request
}

fn host_of(name: &str) -> String {
    format!("{name}.{SUFFIX}")
}

/// Sends a `GET` of `path` on `stream` and answers its status, its body,
/// and when the answer ended, in Unix milliseconds like the fake's `at`.
fn send(mut stream: std::net::TcpStream, host: &str, path: &str) -> (u16, String, f64) {
    stream.set_read_timeout(Some(JOIN_TIMEOUT)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let answered = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        * 1000.0;
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, body.to_string(), answered)
}

/// When the fake first had `name` events that no longer `hold`, after the
/// last that did.
fn ended_at(fake: &FakeTailscaled, name: &str, holds: impl Fn(&Value) -> bool) -> f64 {
    let events = fake.events_named(name);
    let last = events
        .iter()
        .rposition(holds)
        .unwrap_or_else(|| panic!("no {name} event ever held"));
    events
        .get(last + 1)
        .and_then(|event| event["at"].as_f64())
        .unwrap_or_else(|| panic!("the last {name} event still holds: {events:?}"))
}

/// Whether a `serve-config` or `advertise` event names `service`.
fn names(event: &Value, service: &str) -> bool {
    event["config"]["Services"].get(service).is_some()
        || (event["services"].as_array()).is_some_and(|services| services.contains(&json!(service)))
}

#[test]
fn a_clean_stop_finishes_requests_in_flight_before_clearing_the_serve_config() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut daemon =
        harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);
    daemon.create_app("shop");
    commit_served(&daemon, "shop", gated_worker());
    wait_advertised(&fake, &["svc:shop"]);
    wait_serving(data.path(), &["svc:shop"]);

    // shop stays advertised and served until the request its Instance accepted
    // is answered: workerd finishes its connections within stopTimeoutMs of
    // the SIGTERM, which outlasts the held request.
    let request = request_in_flight(&daemon, "shop");
    daemon.stop();
    let (status, body, answered) = request.join().unwrap();
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert!(body.contains("finished"), "{body}");
    let unadvertised = ended_at(&fake, "advertise", |event| names(event, "svc:shop"));
    let cleared = ended_at(&fake, "serve-config", |event| names(event, "svc:shop"));
    assert!(
        answered < unadvertised && unadvertised <= cleared,
        "answered at {answered}, unadvertised at {unadvertised}, cleared at {cleared}"
    );
    assert_eq!(
        serving(data.path()),
        json!({ "config": {}, "closed": true, "shieldsUp": false, "advertise": [] })
    );
    assert!(api.deletes().is_empty());
}

#[test]
fn deleting_an_app_finishes_its_requests_in_flight_before_clearing_its_service() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..tailnet(&fake, &api, runtime.path(), data.path())
    };
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    commit_served(&daemon, "shop", gated_worker());
    deploy(&daemon, "cart");
    wait_advertised(&fake, &["svc:cart", "svc:shop"]);
    wait_serving(data.path(), &["svc:cart", "svc:shop"]);

    // shop stays advertised and served until the request its Instance accepted
    // is answered; only then is the service cleared and its definition
    // deleted. The delete is held at its Registry write until the request
    // is in flight, so the Instance's drain begins while it is.
    proxy.hold_matching("_organism/apps/shop.json");
    let (status, body, answered) = thread::scope(|scope| {
        let delete = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until(
            "the delete's Registry write to be held",
            JOIN_TIMEOUT,
            || proxy.holding().then_some(()),
        );
        let request = request_in_flight(&daemon, "shop");
        proxy.forward_held();
        let (status, body) = delete.join().unwrap();
        assert_eq!(status, 204, "{body}\n{}", daemon.logs());
        request.join().unwrap()
    });
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert!(body.contains("finished"), "{body}");
    let unadvertised = ended_at(&fake, "advertise", |event| names(event, "svc:shop"));
    let cleared = ended_at(&fake, "serve-config", |event| names(event, "svc:shop"));
    assert!(
        answered < unadvertised && unadvertised <= cleared,
        "answered at {answered}, unadvertised at {unadvertised}, cleared at {cleared}"
    );
    assert_eq!(api.deletes(), ["svc:shop"]);
    assert!(api.service("svc:shop").is_none());

    // cart is untouched throughout.
    assert_eq!(advertised(&fake), ["svc:cart"]);
    assert_eq!(
        fake.events_named("serve-config").last().unwrap()["config"],
        serve_config(&daemon, &["cart"])
    );
}

/// Makes the fake node's policy approve only `services` from its next
/// advertise on.
fn approve(data: &Path, services: &[&str]) {
    let dir = data.join("tailscale");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("fake-policy.json"),
        json!({ "approve": services }).to_string(),
    )
    .unwrap();
}

/// The Tailscale Service in the view of the App `name`.
fn service(daemon: &Daemon, name: &str) -> Value {
    let (status, body) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{body}");
    own_service(&body)
}

/// The Service of the Worker an App's view `app` lists under the App's
/// name.
fn own_service(app: &Value) -> Value {
    (app["workers"].as_array().into_iter().flatten())
        .find(|worker| worker["script"] == app["name"])
        .map_or(Value::Null, |worker| worker["service"].clone())
}

/// Waits until the service of the App `name` is in `state`, returning it.
fn wait_service(daemon: &Daemon, name: &str, state: &str) -> Value {
    wait_until(
        &format!("{name}'s service to be {state}"),
        JOIN_TIMEOUT,
        || {
            let service = service(daemon, name);
            (service["state"] == state).then_some(service)
        },
    )
}

/// How many times the fake was told to advertise `service`.
fn advertisements(fake: &FakeTailscaled, service: &str) -> usize {
    fake.events_named("advertise")
        .iter()
        .filter(|event| {
            event["services"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == service)
        })
        .count()
}

#[test]
fn a_service_awaits_approval_until_a_readvertise_finds_it_approved() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    approve(data.path(), &[]);
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);

    // The Commit answers at once, whatever the service's state.
    daemon.create_app("shop");
    commit_served(&daemon, "shop", worker("shop"));

    let shop = wait_service(&daemon, "shop", "awaitingApproval");
    assert_eq!(
        shop,
        json!({
            "service": "svc:shop",
            "url": format!("https://shop.{SUFFIX}"),
            "state": "awaitingApproval",
            "error": null,
        })
    );
    // Advertised again on each pass while it waits, since the node never
    // checks a definition again on its own.
    let before = advertisements(&fake, "svc:shop");
    wait_until("svc:shop to be advertised again", JOIN_TIMEOUT, || {
        (advertisements(&fake, "svc:shop") >= before + 2).then_some(())
    });

    // A definition deleted outside organismd while it waits is defined again.
    api.remove_service("svc:shop");
    wait_until("svc:shop to be defined again", JOIN_TIMEOUT, || {
        api.service("svc:shop").map(|_| ())
    });
    let definitions = api
        .defines()
        .iter()
        .filter(|(definition, _)| definition["name"] == "svc:shop")
        .count();
    assert_eq!(definitions, 2);

    // Approval reaches the node only through a fresh advertise; the App
    // never changes.
    approve(data.path(), &["svc:shop"]);
    let shop = wait_service(&daemon, "shop", "serving");
    assert_eq!(shop["error"], Value::Null);
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(
        own_service(&status["apps"][0])["state"],
        "serving",
        "{status}"
    );
    daemon.wait_for_log("Tailscale Service svc:shop is serving", JOIN_TIMEOUT);

    // Served, it is no longer advertised on every pass.
    let settled = advertisements(&fake, "svc:shop");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(advertisements(&fake, "svc:shop"), settled);

    // organismctl shows the service.
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "SERVICE",
        "svc:shop",
        "serving",
        &format!("https://shop.{SUFFIX}"),
    ] {
        assert!(printed.contains(expected), "missing {expected}: {printed}");
    }
    let output = daemon.organismctl(&["app", "show", "shop"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    for expected in ["TAILSCALE SERVICE", "svc:shop", "SERVICE STATE", "serving"] {
        assert!(printed.contains(expected), "missing {expected}: {printed}");
    }
}

#[test]
fn conflicts_and_failures_never_fail_an_apps_changes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, tailnet(&fake, &api, runtime.path(), data.path()));
    running(&daemon, None);

    // Someone else's service of the App's name is a conflict, left alone.
    let theirs = json!({
        "name": "svc:taken",
        "comment": "someone else's",
        "ports": ["tcp:443"],
        "tags": ["tag:other"],
    });
    api.put_service(theirs.clone());
    deploy(&daemon, "taken");
    let taken = wait_service(&daemon, "taken", "conflict");
    let error = taken["error"].as_str().unwrap();
    assert!(
        error.contains("svc:taken exists and organismd didn't define it")
            && error.contains("someone else's"),
        "{error}"
    );
    let (status, body) = daemon.request("PATCH", "/apps/taken", Some(json!({ "memoryMb": 256 })));
    assert_eq!(status, 200, "{body}");
    assert_eq!(own_service(&body)["state"], "conflict", "{body}");
    assert_eq!(api.service("svc:taken").unwrap(), theirs);
    assert!(
        api.defines()
            .iter()
            .all(|(definition, _)| definition["name"] != "svc:taken")
    );
    assert_eq!(advertisements(&fake, "svc:taken"), 0);
    assert!(
        fake.events_named("serve-config")
            .iter()
            .all(|event| event["config"]["Services"].get("svc:taken").is_none())
    );

    // A Tailscale API outage is an error with its cause, retried with
    // backoff, and logged only as the failures double.
    api.fail_defines(usize::MAX);
    deploy(&daemon, "cart");
    let cart = wait_service(&daemon, "cart", "error");
    assert!(
        cart["error"]
            .as_str()
            .unwrap()
            .contains("fake services outage"),
        "{cart}"
    );
    wait_until("four failed definitions", Duration::from_secs(60), || {
        (api.failed_defines() >= 4).then_some(())
    });
    let logged = daemon.logs().matches("fake services outage").count();
    assert!(
        logged < api.failed_defines(),
        "{logged} log lines for {} failures",
        api.failed_defines()
    );
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains("cart: svc:cart: "), "{printed}");
    assert!(printed.contains("fake services outage"), "{printed}");
    api.fail_defines(0);
    wait_service(&daemon, "cart", "serving");
    assert_eq!(service(&daemon, "taken")["state"], "conflict");

    // So is a LocalAPI failure, for every service but the conflict.
    let outage = data.path().join("tailscale").join("fake-prefs-outage");
    std::fs::write(&outage, "").unwrap();
    deploy(&daemon, "pay");
    let cart = wait_service(&daemon, "cart", "error");
    assert!(
        cart["error"]
            .as_str()
            .unwrap()
            .contains("fake prefs outage"),
        "{cart}"
    );
    assert_eq!(service(&daemon, "taken")["state"], "conflict");
    std::fs::remove_file(&outage).unwrap();
    wait_service(&daemon, "cart", "serving");
    wait_service(&daemon, "pay", "serving");
}

const API_SERVICE: &str = "organism-api";
const API_TOKEN: &str = "fake-api-token";

/// `tailnet`, with the API Service set and, when `listen`, the TCP API.
fn api_tailnet(
    fake: &FakeTailscaled,
    api: &FakeTailscaleApi,
    runtime: &Path,
    data_dir: &Path,
    listen: bool,
) -> DaemonConfig {
    let mut config = tailnet(fake, api, runtime, data_dir);
    let tailscale = config.tailscale.as_mut().unwrap();
    tailscale["apiService"] = json!(API_SERVICE);
    tailscale["apiServiceTags"] = json!(["tag:organism-api"]);
    config.api_token = listen.then(|| API_TOKEN.to_string());
    config
}

/// Waits until the API Service is in `state`, returning it.
fn wait_api_service(daemon: &Daemon, state: &str) -> Value {
    wait_until(
        &format!("the API Service to be {state}"),
        JOIN_TIMEOUT,
        || {
            let service = tailscale_status(daemon)["apiService"].clone();
            (service["state"] == state).then_some(service)
        },
    )
}

#[test]
fn worker_access_cap_follows_the_committed_app_across_all_its_services() {
    if !harness::landlock_abi().is_some_and(|abi| abi >= 9) {
        assert_ne!(
            std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref(),
            Ok("1")
        );
        println!("SKIPPED: Landlock ABI 9 or higher is required");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || DaemonConfig {
        sandbox: Some("landlock".to_string()),
        ..api_tailnet(&fake, &api, runtime.path(), data.path(), true)
    };
    // Keep one Service awaiting approval to exercise unchanged reconciliation.
    let state = serving_file(data.path());
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(
        state.with_file_name("fake-policy.json"),
        json!({ "approve": ["svc:shop", "svc:blog", format!("svc:{API_SERVICE}")] }).to_string(),
    )
    .unwrap();
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    deploy(&daemon, "blog");
    daemon.create_app("shop");
    let shop = daemon.stage(worker("shop"));
    let alias = daemon.stage(worker("shop-alias"));
    let policy =
        r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"#;
    let open = exposed(&shop, "shop", json!({}));
    let mut gated = open.clone();
    gated["access"] = json!({ "version": 1, "policyCount": 1, "requiresCaps": true,
        "digest": "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e",
        "policy": policy });
    let commit = |daemon: &Daemon, root: Value| {
        let (code, body) = daemon.request(
            "POST",
            "/apps/shop/commit",
            Some(json!({
                "defaultScript": "shop",
                "workers": [exposed(&alias, "shop-alias", json!({})), root]
            })),
        );
        assert_eq!(code, 200, "{body}\n{}", daemon.logs());
    };
    let check = |daemon: &Daemon, gated: bool| {
        let mut expected = serve_config(daemon, &["blog", "shop"]);
        let shop_handler = format!("shop.{SUFFIX}:443");
        let alias_handler = format!("shop-alias.{SUFFIX}:443");
        let mut handler =
            expected["Services"]["svc:shop"]["Web"][&shop_handler]["Handlers"]["/"].clone();
        if gated {
            handler["AcceptAppCaps"] = json!(["organism.dev/cap/access"]);
        }
        expected["Services"]["svc:shop"]["Web"][&shop_handler]["Handlers"]["/"] = handler.clone();
        expected["Services"]["svc:shop-alias"] = json!({
            "TCP": { "443": { "HTTPS": true } }, "Web": { alias_handler: { "Handlers": { "/": handler } } }
        });
        expected["Services"][format!("svc:{API_SERVICE}")] = json!({
            "TCP": { "443": { "HTTPS": true } }, "Web": { format!("{API_SERVICE}.{SUFFIX}:443"): {
                "Handlers": { "/": { "Proxy": format!("http://{}", daemon.remote.unwrap()) } }
            } }
        });
        wait_until(
            "the committed Access cap configuration",
            JOIN_TIMEOUT,
            || {
                let current = fake
                    .events_named("serve-config")
                    .last()?
                    .get("config")?
                    .clone();
                (current == expected).then_some(())
            },
        );
    };
    commit(&daemon, gated.clone());
    check(&daemon, true);
    let config_writes = fake.events_named("serve-config").len();
    let advertisements = fake.events_named("advertise").len();
    wait_until(
        "the awaiting alias to be advertised again",
        JOIN_TIMEOUT,
        || (fake.events_named("advertise").len() > advertisements).then_some(()),
    );
    assert_eq!(fake.events_named("serve-config").len(), config_writes);
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    check(&daemon, true);
    commit(&daemon, open);
    check(&daemon, false);
}

#[test]
fn the_api_service_serves_the_api_behind_its_bearer_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    // It proxies to api.listen, so it needs one.
    let output = refusal(
        &harness,
        &bucket,
        api_tailnet(&fake, &api, runtime.path(), data.path(), false),
    );
    assert!(
        output.contains("tailscale.apiService: ") && output.contains("api.listen"),
        "{output}"
    );
    assert!(fake.events().is_empty());

    let daemon = harness.daemon_with(
        &bucket,
        api_tailnet(&fake, &api, runtime.path(), data.path(), true),
    );
    running(&daemon, None);
    let organism = organism_id(&daemon);
    let name = format!("svc:{API_SERVICE}");
    wait_advertised(&fake, &[name.as_str()]);

    // Defined with port 443, its own tags rather than the Apps' and its own
    // ownership marker, before it is served and advertised.
    let mut defined = api.service(&name).unwrap();
    defined.as_object_mut().unwrap().remove("addrs");
    assert_eq!(
        defined,
        json!({
            "name": name,
            "comment": format!("organismd: Organism {organism}, API"),
            "ports": ["tcp:443"],
            "tags": ["tag:organism-api"],
        })
    );
    let defined = defined_at(&api, &name);
    let (served, advertised_at) = served_and_advertised_at(&fake, &name);
    assert!(
        defined < served && served < advertised_at,
        "defined {defined}, served {served}, advertised {advertised_at}"
    );

    // Its Serve config proxies HTTPS 443 to the TCP API.
    let remote = daemon.remote.unwrap();
    let config = fake.events_named("serve-config").last().unwrap()["config"].clone();
    assert_eq!(
        config["Services"][&name],
        json!({
            "TCP": { "443": { "HTTPS": true } },
            "Web": { format!("{API_SERVICE}.{SUFFIX}:443"): {
                "Handlers": { "/": { "Proxy": format!("http://{remote}") } }
            } },
        })
    );

    // What Serve forwards there still needs the bearer token.
    let (status, _) = daemon.remote_request("GET", "/status", None, None);
    assert_eq!(status, 401);
    let (status, _) = daemon.remote_request("GET", "/status", Some("wrong"), None);
    assert_eq!(status, 401);
    let (status, body) = daemon.remote_request("GET", "/status", Some(API_TOKEN), None);
    assert_eq!(status, 200, "{body}");

    // Status reports it.
    let service = wait_api_service(&daemon, "serving");
    assert_eq!(service["service"], name);
    assert_eq!(
        service["url"],
        format!("https://{API_SERVICE}.{SUFFIX}").as_str()
    );
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains(&format!("API Service: {name} serving")),
        "{printed}"
    );

    // No App may take its name; other Apps get services beside it.
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": API_SERVICE })));
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("API Service"),
        "{body}"
    );
    deploy(&daemon, "shop");
    wait_advertised(&fake, &[name.as_str(), "svc:shop"]);
    assert_eq!(service_tags(&api, "svc:shop"), json!(["tag:organism-svc"]));
    assert_eq!(wait_api_service(&daemon, "serving")["service"], name);
}

#[test]
fn a_foreign_api_service_is_a_conflict_left_alone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let name = format!("svc:{API_SERVICE}");
    let theirs = json!({
        "name": name,
        "comment": "someone else's",
        "ports": ["tcp:443"],
        "tags": ["tag:other"],
    });
    api.put_service(theirs.clone());

    let daemon = harness.daemon_with(
        &bucket,
        api_tailnet(&fake, &api, runtime.path(), data.path(), true),
    );
    running(&daemon, None);
    let service = wait_api_service(&daemon, "conflict");
    assert!(
        service["error"]
            .as_str()
            .unwrap()
            .contains("exists and organismd didn't define it"),
        "{service}"
    );

    // An App still gets its service; the foreign one is never touched.
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    assert_eq!(api.service(&name).unwrap(), theirs);
    assert!(
        api.defines()
            .iter()
            .all(|(definition, _)| definition["name"] != name.as_str())
    );
    assert_eq!(advertisements(&fake, &name), 0);
    assert!(
        fake.events_named("serve-config")
            .iter()
            .all(|event| event["config"]["Services"].get(&name).is_none())
    );
    assert_eq!(tailscale_status(&daemon)["apiService"]["state"], "conflict");
}

/// `config` with `tailscale.appMachines` on.
fn app_machines(mut config: DaemonConfig) -> DaemonConfig {
    config.tailscale.as_mut().unwrap()["appMachines"] = json!(true);
    config
}

/// What stands for the data directory of the `tailscaled` of App `app`'s
/// machine: its state is in `tailscale` below it, as the shared node's is
/// below organismd's.
fn machine_data(data: &Path, app: &str) -> PathBuf {
    data.join("apps").join(app)
}

/// The `/` handler Serve has for each name, a Service's label or a
/// machine's name, in the serve configs of every fake below `data`.
fn handlers(data: &Path) -> BTreeMap<String, Value> {
    let apps = std::fs::read_dir(data.join("apps")).into_iter().flatten();
    let nodes = (apps.map(|app| app.unwrap().path())).chain([data.to_path_buf()]);
    let mut handlers = BTreeMap::new();
    for node in nodes {
        let serving = std::fs::read_to_string(serving_file(&node)).unwrap_or_default();
        let serving: Value = serde_json::from_str(&serving).unwrap_or_default();
        let services = serving["config"]["Services"].as_object();
        let configs =
            (services.into_iter().flatten().map(|(_, config)| config)).chain([&serving["config"]]);
        for (host, web) in
            configs.flat_map(|config| config["Web"].as_object().into_iter().flatten())
        {
            let name = host.strip_suffix(&format!(".{SUFFIX}:443")).unwrap();
            handlers.insert(name.to_string(), web["Handlers"]["/"].clone());
        }
    }
    handlers
}

/// The loopback port Serve proxies each name in [`handlers`] to.
fn served_ports(data: &Path) -> BTreeMap<String, u16> {
    (handlers(data).into_iter())
        .map(|(name, handler)| {
            let proxy = handler["Proxy"].as_str().unwrap();
            let port = proxy.rsplit_once(':').unwrap().1.parse().unwrap();
            (name, port)
        })
        .collect()
}

/// Waits until Serve proxies exactly the names `labels`, to ports of
/// which `holds` is true.
fn wait_served_ports(
    data: &Path,
    labels: &[&str],
    holds: impl Fn(&BTreeMap<String, u16>) -> bool,
) -> BTreeMap<String, u16> {
    wait_until(&format!("Serve to proxy {labels:?}"), JOIN_TIMEOUT, || {
        let ports = served_ports(data);
        (ports.keys().map(String::as_str).eq(labels.iter().copied()) && holds(&ports))
            .then_some(ports)
    })
}

/// The address blocks App `name`'s Registry record lists.
fn address_blocks(bucket: &TestBucket, name: &str) -> Vec<u16> {
    let record = bucket.get(&format!("_organism/apps/{name}.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    match record.get("addressBlocks") {
        None => Vec::new(),
        Some(blocks) => serde_json::from_value(blocks.clone()).unwrap(),
    }
}

/// What `GET /` with the Host `host` answers on the loopback `port`.
fn answer_on(port: u16, host: &str) -> (u16, String) {
    let address = format!("127.0.0.1:{port}");
    let response = try_http_get(&address, host, "/", Some(JOIN_TIMEOUT)).unwrap();
    (response.status, response.body)
}

/// Commits App `name` a `worker(script)` with a Service for each of
/// `scripts`, the first its `defaultScript`, and returns organismd's answer.
fn commit_scripts(daemon: &Daemon, name: &str, scripts: &[&str]) -> (u16, Value) {
    commit_in_order(daemon, name, scripts, scripts[0])
}

/// `commit_scripts` with `default` as the `defaultScript`.
fn commit_in_order(daemon: &Daemon, name: &str, scripts: &[&str], default: &str) -> (u16, Value) {
    let workers: Vec<Value> = (scripts.iter())
        .map(|script| exposed(&daemon.stage(worker(script)), script, json!({})))
        .collect();
    let request = json!({ "workers": workers, "defaultScript": default });
    daemon.request("POST", &format!("/apps/{name}/commit"), Some(request))
}

#[test]
fn each_workers_address_leads_to_a_listener_of_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart", "admin"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    // Three addresses take two address blocks: address i has port i % 2 of
    // slot A of block i / 2.
    let blocks = address_blocks(&bucket, "shop");
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    let public = port(&daemon, "shop") as u16;
    wait_machine(&daemon, "shop", "serving");
    let ports = wait_served_ports(data.path(), &["admin", "cart", "shop"], |_| true);
    assert_eq!(ports["shop"], blocks[0]);
    assert_eq!(ports["cart"], blocks[0] + 1);
    assert_eq!(ports["admin"], blocks[1]);
    assert!(!blocks.contains(&public), "{blocks:?} {public}");

    // Whatever Host the caller sends, X-Forwarded-Host included, an address
    // reaches its own Worker, which sees that Host.
    for script in ["shop", "cart", "admin"] {
        for host in ["shop", "cart", "admin", "other"] {
            let host = format!("{host}.{SUFFIX}");
            let answer = answer_on(ports[script], &host);
            assert_eq!(answer, (200, format!("{script} {host}")));
        }
        let stream = std::net::TcpStream::connect(("127.0.0.1", ports[script])).unwrap();
        stream.set_read_timeout(Some(JOIN_TIMEOUT)).unwrap();
        let (mut writer, mut answer) = (&stream, String::new());
        write!(
            writer,
            "GET / HTTP/1.1\r\nHost: {script}.{SUFFIX}\r\nX-Forwarded-Host: shop.{SUFFIX}\r\nX-Forwarded-Host: cart.{SUFFIX}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        (&stream).read_to_string(&mut answer).unwrap();
        assert!(
            answer.contains(&format!("{script} {script}.{SUFFIX}")),
            "{answer}"
        );
        let node = match script {
            "shop" => machine_data(data.path(), "shop"),
            _ => data.path().to_path_buf(),
        };
        assert_eq!(through_serve(serve_port(&node), script).0, 200);
    }
    // The public port keeps the Router, which picks the Worker by Host.
    for (host, script) in [("cart", "cart"), ("admin", "admin"), ("other", "shop")] {
        let host = format!("{host}.{SUFFIX}");
        assert_eq!(answer_on(public, &host), (200, format!("{script} {host}")));
    }
}

/// Sends `request`, a whole HTTP/1.1 request, to the loopback `port` and
/// returns the status and everything answered.
fn send_raw(port: u16, request: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(JOIN_TIMEOUT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let status = answer
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok());
    (
        status.unwrap_or_else(|| panic!("no status: {answer}")),
        answer,
    )
}

/// The pid of App `name`'s one Instance.
fn instance_pid(daemon: &Daemon, name: &str) -> u32 {
    let (_, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    app["instances"][0]["pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("{app}")) as u32
}

#[test]
fn a_gated_worker_keeps_its_gate_at_its_own_listener() {
    if !harness::landlock_abi().is_some_and(|abi| abi >= 9) {
        assert_ne!(
            std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref(),
            Ok("1")
        );
        println!("SKIPPED: Landlock ABI 9 or higher is required");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            sandbox: Some("landlock".to_string()),
            ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
        },
    );
    running(&daemon, None);
    daemon.create_app("shop");
    let mut gated = exposed(&daemon.stage(worker("admin")), "admin", json!({}));
    let access = json!({ "version": 1, "policyCount": 1, "requiresCaps": true,
        "digest": "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e",
        "policy": r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"# });
    gated["access"] = access.clone();
    let open = exposed(&daemon.stage(worker("shop")), "shop", json!({}));
    let request = json!({ "workers": [open, gated], "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    // Serve is asked for grant evidence only where it leads to the gate.
    let ports = wait_served_ports(data.path(), &["admin", "shop"], |_| true);
    let serving = handlers(data.path());
    let caps = json!(["organism.dev/cap/access"]);
    assert_eq!(serving["admin"]["AcceptAppCaps"], caps);
    assert!(serving["shop"].get("AcceptAppCaps").is_none());

    let ask = |port: u16, host: &str, headers: &str| {
        let host = format!("Host: {host}.{SUFFIX}\r\nConnection: close\r\n");
        send_raw(port, &format!("GET / HTTP/1.1\r\n{host}{headers}\r\n"))
    };
    let grant = |worker: &str| {
        let grant = json!({ "organism.dev/cap/access": [
            { "v": 1, "app": "shop", "worker": worker, "service": "ci" }
        ] });
        format!("Tailscale-App-Capabilities: {grant}\r\n")
    };
    for host in ["admin", "shop"] {
        assert_eq!(ask(ports["admin"], host, "").0, 403, "{host}");
        assert_eq!(ask(ports["admin"], host, &grant("shop")).0, 403, "{host}");
        let (status, answer) = ask(ports["admin"], host, &grant("admin"));
        assert_eq!(status, 200, "{answer}");
        assert!(
            answer.contains(&format!("admin {host}.{SUFFIX}")),
            "{answer}"
        );
        let (status, answer) = ask(ports["shop"], host, "");
        assert_eq!(status, 200, "{answer}");
        assert!(
            answer.contains(&format!("shop {host}.{SUFFIX}")),
            "{answer}"
        );
    }
    // Through the public port the Router gates it as before.
    let public = port(&daemon, "shop") as u16;
    assert_eq!(ask(public, "admin", "").0, 403);

    // A gated Primary Worker has its machine ask for the evidence, and its
    // Service beside it doesn't.
    daemon.create_app("vault");
    let mut gated = exposed(&daemon.stage(worker("vault")), "vault", json!({}));
    gated["access"] = access;
    let open = exposed(&daemon.stage(worker("lobby")), "lobby", json!({}));
    let request = json!({ "workers": [gated, open], "defaultScript": "vault" });
    let (status, body) = daemon.request("POST", "/apps/vault/commit", Some(request));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let labels = ["admin", "lobby", "shop", "vault"];
    let ports = wait_served_ports(data.path(), &labels, |_| true);
    let serving = handlers(data.path());
    assert_eq!(serving["vault"]["AcceptAppCaps"], caps);
    assert!(serving["lobby"].get("AcceptAppCaps").is_none());
    assert_eq!(ask(ports["vault"], "lobby", "").0, 403);
    assert_eq!(ask(ports["lobby"], "vault", "").0, 200);
}

#[test]
fn a_listener_treats_a_request_as_the_public_port_does() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            router_body_limit: Some(16),
            ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
        },
    );
    running(&daemon, None);
    daemon.create_app("shop");
    let page = b"<h1>a page</h1>";
    let digest: String = (sha2::Sha256::digest(page).iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (status, body) = daemon.request_bytes("PUT", &format!("/artifacts/assets/{digest}"), page);
    assert_eq!(status, 204, "{body}");
    let echo = daemon.stage(json!({
        "module": { "name": "worker.js", "content": r#"export default {
  async fetch(request) {
    const body = await request.text();
    const headers = Object.fromEntries(request.headers);
    return new Response(JSON.stringify({ url: request.url, body, headers }));
  },
};"# },
        "config": { "compatibility_date": "2026-09-01" },
    }));
    let site = daemon.stage(json!({
        "config": { "compatibility_date": "2026-09-01", "assets": {} },
        "assets": [{ "path": "index.html", "sha256": digest, "size": page.len() }],
    }));
    let request = json!({
        "workers": [exposed(&echo, "echo", json!({})), exposed(&site, "site", json!({}))],
        "defaultScript": "echo",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let ports = wait_served_ports(data.path(), &["echo", "site"], |_| true);
    let public = port(&daemon, "shop") as u16;

    let head = format!(
        "POST /a/b?c=d HTTP/1.1\r\nHost: echo.{SUFFIX}\r\nConnection: close\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: echo.{SUFFIX}\r\nX-Forwarded-For: 100.100.7.7\r\nTailscale-User-Login: someone@example.com\r\n"
    );
    let declared = |body: &str| format!("{head}Content-Length: {}\r\n\r\n{body}", body.len());
    let chunked = |body: &str| {
        format!(
            "{head}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        )
    };
    let content = |answer: &str| answer.split_once("\r\n\r\n").unwrap().1.to_string();
    for request in [declared("sixteen bytes ok"), chunked("sixteen bytes ok")] {
        let (status, own) = send_raw(ports["echo"], &request);
        assert_eq!(status, 200, "{own}");
        assert!(own.contains("sixteen bytes ok"), "{own}");
        assert!(own.contains("/a/b?c=d"), "{own}");
        assert!(own.contains(r#""x-forwarded-proto":"https""#), "{own}");
        assert_eq!(content(&own), content(&send_raw(public, &request).1));
    }
    for request in [declared("seventeen bytes !"), chunked("seventeen bytes !")] {
        assert_eq!(send_raw(ports["echo"], &request).0, 413);
        assert_eq!(send_raw(public, &request).0, 413);
    }

    // A Worker of static assets alone has a listener too.
    let (status, page) = answer_on(ports["site"], &format!("echo.{SUFFIX}"));
    assert_eq!((status, page.as_str()), (200, "<h1>a page</h1>"));
}

#[test]
fn public_hostnames_keep_the_router_beside_the_listeners() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let fakes = FakePublic::default();
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.public = Some(fakes.config(&["example.com"]));
    config.env[0].1 = format!("{}:{}", fakes.dir().display(), fake.path());
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let mut cart = exposed(&daemon.stage(worker("cart")), "cart", json!({}));
    cart["public"] = json!({ "hostnames": ["buy.example.com"] });
    let shop = exposed(&daemon.stage(worker("shop")), "shop", json!({}));
    let request = json!({ "workers": [shop, cart], "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    let public = port(&daemon, "shop") as u16;
    let ports = wait_served_ports(data.path(), &["cart", "shop"], |_| true);
    assert!(!ports.values().any(|port| *port == public), "{ports:?}");
    wait_until("Pingap to route the hostname", JOIN_TIMEOUT, || {
        (pingap_routes(data.path()).get("buy.example.com") == Some(&format!("127.0.0.1:{public}")))
            .then_some(())
    });
    let answer = answer_on(public, "buy.example.com");
    assert_eq!(answer, (200, "cart buy.example.com".to_string()));
}

#[test]
fn rolls_that_change_the_addresses_fail_no_request() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let commit = |scripts: &[&str]| {
        let (status, body) = commit_scripts(&daemon, "shop", scripts);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    commit(&["shop", "cart", "admin"]);
    let first = address_blocks(&bucket, "shop");
    wait_advertised(&fake, &["svc:admin", "svc:cart"]);
    wait_served_ports(data.path(), &["admin", "cart", "shop"], |_| true);
    // Its shields go down for the first time only after its config is served.
    let joined = wait_machine(&daemon, "shop", "serving");
    let node = machine_data(data.path(), "shop");
    let (machine, shared) = (serve_port(&node), serve_port(data.path()));
    let keys = api.keys().len();
    // Holds Serve on the old listeners for a while after the new Instance
    // serves, which the Roll must wait out: longest on the machine, which
    // the Roll waits for as it does for the shared node.
    for (node, delay) in [(node.as_path(), "3000"), (data.path(), "1500")] {
        let file = node.join("tailscale/fake-serve-config-delay-ms");
        std::fs::write(file, delay).unwrap();
    }

    let done = AtomicBool::new(false);
    // Every Roll keeps the first two, so none of their requests may fail.
    let answers: Vec<(&str, (u16, String, String))> = thread::scope(|scope| {
        let requests: Vec<_> = ([("shop", machine), ("cart", shared)].into_iter())
            .map(|(script, serve)| {
                let done = &done;
                scope.spawn(move || {
                    let mut answers = Vec::new();
                    while !done.load(Ordering::SeqCst) {
                        answers.push((script, through_serve(serve, script)));
                        thread::sleep(Duration::from_millis(5));
                    }
                    answers
                })
            })
            .collect();
        let stop = StopOnDrop(&done);
        thread::sleep(Duration::from_millis(300));

        // Growing keeps the blocks, takes one more, and the other Slot.
        let old = instance_pid(&daemon, "shop");
        commit(&["shop", "cart", "admin", "blog", "docs"]);
        assert!(!process_alive(old));
        let grown = address_blocks(&bucket, "shop");
        assert_eq!(grown.len(), 3, "{grown:?}");
        assert_eq!(grown[..2], first[..]);
        let labels = ["admin", "blog", "cart", "docs", "shop"];
        let ports = wait_served_ports(data.path(), &labels, |_| true);
        for (script, port) in [
            ("shop", grown[0] + 2),
            ("cart", grown[0] + 3),
            ("admin", grown[1] + 2),
            ("blog", grown[1] + 3),
            ("docs", grown[2] + 2),
        ] {
            assert_eq!(ports[script], port, "{script}");
            let answer = answer_on(port, "other.test");
            assert_eq!(answer, (200, format!("{script} other.test")));
        }

        // A Roll of the App's settings keeps every block.
        let old = instance_pid(&daemon, "shop");
        let patch = Some(json!({ "memoryMb": 192 }));
        let (status, body) = daemon.request("PATCH", "/apps/shop", patch);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        assert!(!process_alive(old));
        assert_eq!(address_blocks(&bucket, "shop"), grown);
        assert_eq!(served_ports(data.path())["docs"], grown[2]);

        // Shrinking drops the last blocks.
        let old = instance_pid(&daemon, "shop");
        commit(&["shop", "cart"]);
        assert!(!process_alive(old));
        assert_eq!(address_blocks(&bucket, "shop"), grown[..1]);
        let ports = wait_served_ports(data.path(), &["cart", "shop"], |_| true);
        assert_eq!(ports["shop"], grown[0] + 2);
        thread::sleep(Duration::from_millis(300));
        drop(stop);
        (requests.into_iter())
            .flat_map(|requests| requests.join().unwrap())
            .collect()
    });
    let failed: Vec<_> = (answers.iter())
        .filter(|(script, (status, body, _))| {
            *status != 200 || *body != format!("{script} {script}.{SUFFIX}")
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} requests failed: {failed:?}",
        failed.len(),
        answers.len()
    );
    for script in ["shop", "cart"] {
        let mut targets: Vec<&str> = (answers.iter())
            .filter(|(from, _)| *from == script)
            .map(|(_, (_, _, target))| target.as_str())
            .collect();
        targets.dedup();
        assert_eq!(targets.len(), 4, "one listener per generation: {targets:?}");
    }
    // A machine that serves lets connections in through every Roll.
    let shields = machine_events_named(&fake, data.path(), "shop", "shields");
    assert!(
        shields.iter().all(|event| event["up"] == false),
        "{shields:?}"
    );
    // Each Roll is one write, which leaves what every port does as it was.
    let writes = machine_events_named(&fake, data.path(), "shop", "serve-config");
    assert_eq!(writes.len(), 5, "{writes:?}");
    let https = json!({ "443": { "HTTPS": true } });
    for write in &writes {
        assert_eq!(
            (&write["config"]["TCP"], &write["closed"]),
            (&https, &json!(true))
        );
    }
    // The machine itself is the one that joined first.
    let now = machine_view(&daemon, "shop");
    assert_eq!((&now["pid"], &now["restarts"]), (&joined["pid"], &json!(0)));
    assert_eq!(api.keys().len(), keys);
    println!("{} requests, none failed", answers.len());
}

/// Ends the request loops of a test that panics between them.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn apps_never_share_a_block_and_a_refused_commit_releases_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let first = harness::free_blocks(5);
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.port_range = Some((first, first + 19));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    daemon.create_app("blog");
    let kept = address_blocks(&bucket, "shop");
    let pid = instance_pid(&daemon, "shop");

    // Two more blocks are free. A Commit of five addresses takes both while
    // its candidate starts, which fails.
    let broken = daemon.stage(json!({
        "module": { "name": "worker.js", "content": "throw new Error('no start');" },
        "config": { "compatibility_date": "2026-09-01" },
    }));
    let workers: Vec<Value> = (["shop", "a", "b", "c", "d"].iter())
        .map(|script| exposed(&broken, script, json!({})))
        .collect();
    let request = json!({ "workers": workers, "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 500, "{body}");
    assert_eq!(address_blocks(&bucket, "shop"), kept);
    assert_eq!(instance_pid(&daemon, "shop"), pid);

    // So another App can have both, and then none is left.
    let (status, body) = commit_scripts(&daemon, "blog", &["blog", "news", "feed"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let mut blocks: Vec<u16> = (["shop", "blog"].iter())
        .flat_map(|app| {
            let public = port(&daemon, app) as u16;
            [public - (public - first) % 4]
                .into_iter()
                .chain(address_blocks(&bucket, app))
        })
        .collect();
    blocks.sort_unstable();
    assert_eq!(
        blocks,
        [first, first + 4, first + 8, first + 12, first + 16]
    );
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "a", "b"]);
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("no free port block"), "{body}");
    assert_eq!(address_blocks(&bucket, "shop"), kept);

    // A block an App drops is free once its old Instance is gone.
    let (status, body) = commit_scripts(&daemon, "blog", &["blog", "news"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "a", "b"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let labels = ["a", "b", "blog", "news", "shop"];
    let ports = wait_served_ports(data.path(), &labels, |_| true);
    for script in labels {
        let answer = answer_on(ports[script], "other.test");
        assert_eq!(answer, (200, format!("{script} other.test")));
    }

    // A finished delete leaves a record an older organismd can read.
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert_eq!(address_blocks(&bucket, "shop"), [0u16; 0]);
}

#[test]
fn a_restart_brings_the_listeners_back_on_their_ports() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let first = harness::free_blocks(6);
    let config = || DaemonConfig {
        port_range: Some((first, first + 23)),
        ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    daemon.create_app("shop");
    let scripts = ["shop", "cart", "admin"];
    // Twice, so the Instance is in Slot B.
    for _ in 0..2 {
        let (status, body) = commit_scripts(&daemon, "shop", &scripts);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    }
    let labels = ["admin", "cart", "shop"];
    let blocks = address_blocks(&bucket, "shop");
    let public = port(&daemon, "shop");
    let ports = wait_served_ports(data.path(), &labels, |ports| ports["shop"] == blocks[0] + 2);
    let answers = |ports: &BTreeMap<String, u16>| {
        for script in scripts {
            let answer = answer_on(ports[script], "other.test");
            assert_eq!(answer, (200, format!("{script} other.test")));
        }
    };
    answers(&ports);

    // A crash.
    let killed = instance_pid(&daemon, "shop");
    signal(killed, libc::SIGKILL);
    wait_until("the Instance to restart", RESTART_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        let instance = &app["instances"][0];
        (instance["pid"] != killed && instance["ready"] == true).then_some(())
    });
    assert_eq!(served_ports(data.path()), ports);
    answers(&ports);

    // A daemon restart.
    daemon.stop();
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    assert_eq!(wait_served_ports(data.path(), &labels, |_| true), ports);
    assert_eq!(address_blocks(&bucket, "shop"), blocks);
    answers(&ports);
    daemon.stop();

    // A port something else took meanwhile replaces its block alone, and
    // the record names the new one.
    let squatter = std::net::TcpListener::bind(("127.0.0.1", ports["cart"])).unwrap();
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    let moved = wait_served_ports(data.path(), &labels, |moved| {
        moved["cart"] != ports["cart"] && moved["shop"] != ports["shop"]
    });
    let replaced = address_blocks(&bucket, "shop");
    assert_ne!(replaced[0], blocks[0]);
    assert_eq!(replaced[1], blocks[1]);
    assert_eq!(moved["shop"], replaced[0] + 2);
    assert_eq!(moved["cart"], replaced[0] + 3);
    assert_eq!(moved["admin"], ports["admin"]);
    assert_eq!(port(&daemon, "shop"), public);
    answers(&moved);
    drop(squatter);

    // A Roll never replaces one: it is refused and the old Instance serves.
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", replaced[1])).unwrap();
    let (status, body) = commit_scripts(&daemon, "shop", &scripts);
    assert_eq!(status, 409, "{body}");
    assert!(
        body.to_string().contains("address blocks, is taken"),
        "{body}"
    );
    assert_eq!(address_blocks(&bucket, "shop"), replaced);
    answers(&moved);
}

#[test]
fn an_app_takes_the_setting_up_at_its_next_commit_and_keeps_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let off = || tailnet(&fake, &api, runtime.path(), data.path());
    let labels = ["cart", "shop"];
    let commit = |daemon: &Daemon| {
        let (status, body) = commit_scripts(daemon, "shop", &["shop", "cart"]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        body["version"].clone()
    };
    let served_on_public_port = |daemon: &Daemon| {
        let public = port(daemon, "shop") as u16;
        let ports = wait_served_ports(data.path(), &labels, |ports| {
            ports.values().all(|port| *port == public)
        });
        assert_eq!(address_blocks(&bucket, "shop"), [0u16; 0]);
        for label in labels {
            let answer = answer_on(ports[label], &format!("{label}.{SUFFIX}"));
            assert_eq!(answer, (200, format!("{label} {label}.{SUFFIX}")));
        }
    };
    let served_on_listeners = |daemon: &Daemon| {
        let public = port(daemon, "shop") as u16;
        let ports = wait_served_ports(data.path(), &labels, |ports| {
            ports.values().all(|port| *port != public)
        });
        assert_eq!(address_blocks(&bucket, "shop").len(), 1);
        for label in labels {
            let answer = answer_on(ports[label], "other.test");
            assert_eq!(answer, (200, format!("{label} other.test")));
        }
    };

    let mut daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    daemon.create_app("shop");
    let without = commit(&daemon);
    served_on_public_port(&daemon);
    daemon.stop();

    let mut daemon = harness.daemon_with(&bucket, app_machines(off()));
    running(&daemon, None);
    served_on_public_port(&daemon);
    let patch = Some(json!({ "memoryMb": 192 }));
    let (status, body) = daemon.request("PATCH", "/apps/shop", patch);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    served_on_public_port(&daemon);
    assert_ne!(commit(&daemon), without);
    served_on_listeners(&daemon);
    daemon.stop();

    // The App has a machine now, which keeps the listeners.
    let daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    served_on_listeners(&daemon);
    commit(&daemon);
    served_on_listeners(&daemon);
    assert_eq!(recorded_machine(&bucket, "shop"), json!({ "name": "shop" }));
}

#[test]
fn ports_serve_is_slow_to_leave_go_to_nobody_else() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // Two blocks for shop, one it drops, and blog's Port block.
    let first = harness::free_blocks(4);
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.port_range = Some((first, first + 15));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    daemon.create_app("blog");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart", "admin"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let blocks = address_blocks(&bucket, "shop");
    let old = wait_served_ports(data.path(), &["admin", "cart", "shop"], |_| true);

    // Serve takes longer than the Roll waits, and than organismd waits for
    // the write's answer.
    let nodes = [data.path().to_path_buf(), machine_data(data.path(), "shop")];
    let delays = nodes.map(|node| node.join("tailscale/fake-serve-config-delay-ms"));
    for delay in &delays {
        std::fs::write(delay, "20000").unwrap();
    }
    let (status, body) = commit_in_order(&daemon, "shop", &["cart", "shop"], "shop");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(address_blocks(&bucket, "shop"), blocks[..1]);
    assert_eq!(served_ports(data.path()), old, "Serve still leads there");

    // blog can't have the dropped block, nor shop go back to the ports its
    // two addresses would now be the other way round on.
    let (status, body) = commit_scripts(&daemon, "blog", &["blog"]);
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("no free port block"), "{body}");
    // The refusal says it is the tailnet that is behind, and why.
    let cause = wait_until("the service's error", JOIN_TIMEOUT, || {
        let error = service(&daemon, "shop")["error"].clone();
        error.as_str().map(str::to_owned)
    });
    let (status, body) = commit_in_order(&daemon, "shop", &["cart", "shop"], "shop");
    assert_eq!(status, 409, "{body}");
    let refusal = body["error"].as_str().unwrap();
    assert!(refusal.contains("Serve still leads to"), "{refusal}");
    assert!(refusal.contains("the tailnet node is Running"), "{refusal}");
    assert!(refusal.contains(&cause), "{refusal}");
    assert_eq!(served_ports(data.path()), old, "Serve still leads there");

    // Once Serve has moved on, both can.
    for delay in &delays {
        std::fs::remove_file(delay).unwrap();
    }
    for (app, scripts) in [("blog", &["blog"][..]), ("shop", &["cart", "shop"][..])] {
        wait_until("Serve to leave the old ports", 2 * JOIN_TIMEOUT, || {
            let (status, body) = commit_in_order(&daemon, app, scripts, app);
            assert!(status == 200 || status == 409, "{body}");
            (status == 200).then_some(())
        });
    }
    assert_eq!(address_blocks(&bucket, "blog"), blocks[1..]);
    let labels = ["blog", "cart", "shop"];
    let ports = wait_served_ports(data.path(), &labels, |ports| {
        ports["cart"] == blocks[0] && ports["shop"] == blocks[0] + 1
    });
    for script in labels {
        let answer = answer_on(ports[script], "other.test");
        assert_eq!(answer, (200, format!("{script} other.test")));
    }
}

/// Keeps every serve-config write of the fake in `data` from taking effect
/// for as long as the test runs, or until the returned file is removed.
fn stall_serve(data: &Path) -> std::path::PathBuf {
    let delay = data.join("tailscale/fake-serve-config-delay-ms");
    std::fs::write(&delay, "300000").unwrap();
    delay
}

#[test]
fn a_commit_after_a_crash_never_takes_ports_a_service_leads_to_for_another_worker() {
    a_commit_after_a_crash_takes_no_port_led_to("cart");
}

#[test]
fn a_commit_after_a_crash_never_takes_a_port_the_machine_leads_to_for_another_worker() {
    a_commit_after_a_crash_takes_no_port_led_to("shop");
}

/// Commits after a crash while Serve is stuck for `stuck` alone: shop, which
/// its App's machine serves, or cart, a Service of the shared node.
fn a_commit_after_a_crash_takes_no_port_led_to(stuck: &str) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let first = harness::free_blocks(4);
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.port_range = Some((first, first + 15));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let blocks = address_blocks(&bucket, "shop");
    let labels = ["cart", "shop"];
    let old = wait_served_ports(data.path(), &labels, |_| true);

    // A Roll that Serve never follows for `stuck`, which so leads to the slot
    // the next Commit takes.
    let delay = stall_serve(&match stuck {
        "shop" => machine_data(data.path(), "shop"),
        _ => data.path().to_path_buf(),
    });
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(address_blocks(&bucket, "shop"), blocks);

    // The Commit has to come before the crashed Instance is back. Each crash
    // makes that wait longer, so one that comes too late tries again.
    let committed = (0..4).any(|_| {
        let killed = instance_pid(&daemon, "shop");
        signal(killed, libc::SIGKILL);
        wait_until("the crash to be noticed", RESTART_TIMEOUT, || {
            let (_, app) = daemon.request("GET", "/apps/shop", None);
            app["instances"][0]["backoff"].is_object().then_some(())
        });
        let (status, body) = commit_in_order(&daemon, "shop", &["cart", "shop"], "shop");
        assert!(status == 200 || status == 409, "{body}");
        if status == 409 {
            wait_until("the Instance to restart", RESTART_TIMEOUT, || {
                let (_, app) = daemon.request("GET", "/apps/shop", None);
                (app["instances"][0]["ready"] == true).then_some(())
            });
        }
        status == 200
    });
    assert!(committed, "{}", daemon.logs());

    // Serve still leads there, and nothing there answers for another Worker.
    assert_eq!(served_ports(data.path())[stuck], old[stuck]);
    let address = format!("127.0.0.1:{}", old[stuck]);
    if let Ok(answer) = try_http_get(&address, "other.test", "/", Some(JOIN_TIMEOUT)) {
        assert_eq!(answer.body, format!("{stuck} other.test"));
    }
    let replaced = address_blocks(&bucket, "shop");
    assert_ne!(replaced, blocks);

    // Once Serve moves on, each service leads to its Worker in the new block.
    std::fs::remove_file(&delay).unwrap();
    let ports = wait_until("Serve to move on", 2 * JOIN_TIMEOUT, || {
        let ports = served_ports(data.path());
        let moved = ports.get("cart") == Some(&replaced[0])
            && ports.get("shop") == Some(&(replaced[0] + 1));
        moved.then_some(ports)
    });
    for script in labels {
        let answer = answer_on(ports[script], "other.test");
        assert_eq!(answer, (200, format!("{script} other.test")));
    }
}

#[test]
fn rolls_that_keep_each_ports_worker_go_on_while_serve_is_stuck() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let commit = |scripts: &[&str]| {
        let (status, body) = commit_scripts(&daemon, "shop", scripts);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    commit(&["shop", "cart"]);
    let blocks = address_blocks(&bucket, "shop");
    let old = wait_served_ports(data.path(), &["cart", "shop"], |_| true);

    // The second Roll is back in the slot Serve never left, where each
    // Worker has the port it had.
    for node in [data.path().to_path_buf(), machine_data(data.path(), "shop")] {
        stall_serve(&node);
    }
    commit(&["shop", "cart"]);
    commit(&["shop", "cart"]);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["instances"][0]["generation"], 2, "{app}");
    assert_eq!(address_blocks(&bucket, "shop"), blocks);
    assert_eq!(served_ports(data.path()), old, "Serve still leads there");
    for script in ["cart", "shop"] {
        let answer = answer_on(old[script], "other.test");
        assert_eq!(answer, (200, format!("{script} other.test")));
    }
}

/// App `name`'s machine as its view reports it.
fn machine_view(daemon: &Daemon, name: &str) -> Value {
    app_view(daemon, name)["machine"].clone()
}

fn app_view(daemon: &Daemon, name: &str) -> Value {
    let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{app}");
    app
}

/// Waits until App `name`'s machine is in `state`, returning its view.
fn wait_machine(daemon: &Daemon, name: &str, state: &str) -> Value {
    let what = format!("{name}'s machine to be {state}");
    wait_until(&what, RESTART_TIMEOUT, || {
        let machine = machine_view(daemon, name);
        (machine["state"] == state).then_some(machine)
    })
}

/// The events of the `tailscaled` that is App `name`'s machine, oldest
/// first.
fn machine_events(fake: &FakeTailscaled, data: &Path, name: &str) -> Vec<Value> {
    let state_dir = machine_data(data, name).join("tailscale");
    let mut events = fake.events();
    events.retain(|event| event["statedir"] == state_dir.display().to_string());
    events
}

/// Those of [`machine_events`] called `event`.
fn machine_events_named(fake: &FakeTailscaled, data: &Path, name: &str, event: &str) -> Vec<Value> {
    let mut events = machine_events(fake, data, name);
    events.retain(|logged| logged["event"] == event);
    events
}

/// Asserts that shop's machine was only ever told to close its ports.
fn assert_closed_once(fake: &FakeTailscaled, data: &Path) {
    let writes = machine_events_named(fake, data, "shop", "serve-config");
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        (&writes[0]["config"], &writes[0]["closed"]),
        (&json!({}), &json!(true))
    );
}

/// Whether App `name`'s machine lets no connection in.
fn shields_up(data: &Path, name: &str) -> bool {
    let serving = std::fs::read_to_string(serving_file(&machine_data(data, name))).unwrap();
    let serving: Value = serde_json::from_str(&serving).unwrap();
    serving["shieldsUp"] == true
}

/// The machine App `name`'s Registry record gives it.
fn recorded_machine(bucket: &TestBucket, name: &str) -> Value {
    let record = bucket.get(&format!("_organism/apps/{name}.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    record["machine"].clone()
}

#[test]
fn a_new_app_joins_as_its_own_machine_which_serves_its_primary_worker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    assert_eq!(machine_view(&daemon, "shop"), Value::Null);
    assert_eq!(fake.events_named("spawn").len(), 1);

    // The Commit doesn't wait for the machine, whose join is retried.
    api.fail_keys(1);
    let (status, body) = commit_scripts(&daemon, "shop", &["site", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let machine = wait_machine(&daemon, "shop", "serving");
    wait_advertised(&fake, &["svc:cart"]);
    assert!(daemon.logs().contains("App shop: "), "{}", daemon.logs());

    // One single-use, pre-authorized, ephemeral key with the App tags.
    let keys = api.keys();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!(
        keys[1]["capabilities"]["devices"]["create"],
        json!({
            "reusable": false,
            "ephemeral": true,
            "preauthorized": true,
            "tags": ["tag:organism-app"],
        })
    );

    // Its tailscaled runs as the shared one does, with a state directory and
    // a socket of its own, and never sees the client secret.
    let events = machine_events(&fake, data.path(), "shop");
    let state_dir = data.path().join("apps/shop/tailscale");
    let args: Vec<&str> = (events[0]["args"].as_array().unwrap().iter())
        .map(|arg| arg.as_str().unwrap())
        .collect();
    for arg in [
        "--no-logs-no-support",
        "--tun=userspace-networking",
        "--port=0",
    ] {
        assert!(args.contains(&arg), "{args:?}");
    }
    let socket = (args.iter())
        .find_map(|arg| arg.strip_prefix("--socket="))
        .unwrap();
    // Alone in its directory, which the App's Outbound filter is granted.
    let own = (Path::new(socket).strip_prefix(socket_dir(runtime.path()))).unwrap();
    assert_eq!(own.components().count(), 2, "{socket}");
    assert_eq!(mode(&socket_dir(runtime.path())), 0o700);
    assert_eq!(events[0]["home"], state_dir.display().to_string());
    let env = events[0]["env"].to_string();
    assert!(!env.contains("ORGANISM_") && !env.contains("AWS_"), "{env}");
    assert!(!json!(events).to_string().contains(CLIENT_SECRET));
    let starts = machine_events_named(&fake, data.path(), "shop", "start");
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(starts[0]["authKey"], "tskey-auth-fake2-ephemeral");
    assert_eq!(
        starts[0]["prefs"],
        json!({
            "WantRunning": true,
            "Hostname": "site",
            "AdvertiseTags": ["tag:organism-app"],
            "ShieldsUp": true,
        })
    );

    // It serves the Primary Worker over HTTPS 443, and no Service, ever.
    let ports = wait_served_ports(data.path(), &["cart", "site"], |_| true);
    let config = |port: u16| {
        json!({
            "TCP": { "443": { "HTTPS": true } },
            "Web": { (format!("site.{SUFFIX}:443")): {
                "Handlers": { "/": { "Proxy": format!("http://127.0.0.1:{port}") } },
            } },
        })
    };
    let writes = machine_events_named(&fake, data.path(), "shop", "serve-config");
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(
        writes[0]["config"],
        json!({ "TCP": { "443": { "HTTPS": true } } })
    );
    assert_eq!(writes[1]["config"], config(ports["site"]));
    // With every other port closed, which it lets in only then.
    assert!(
        writes.iter().all(|write| write["closed"] == true),
        "{writes:?}"
    );
    let events = machine_events(&fake, data.path(), "shop");
    let last: Vec<_> = (events.iter().rev().take(2))
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    assert_eq!(last, ["shields", "serve-config"], "{events:?}");
    assert!(!shields_up(data.path(), "shop"));
    assert!(machine_events_named(&fake, data.path(), "shop", "advertise").is_empty());
    assert!(api.service("svc:site").is_none());
    let node = machine_data(data.path(), "shop");
    let (status, body, _) = through_serve(serve_port(&node), "site");
    assert_eq!((status, body), (200, format!("site site.{SUFFIX}")));
    // Counted as a request from outside, as one to the App's public port is.
    let triggers = wait_until("the request to be counted", JOIN_TIMEOUT, || {
        let (_, metrics) = daemon.request("GET", "/apps/shop/metrics?worker=site", None);
        (metrics["series"].as_array()?.iter())
            .flat_map(|series| series["points"].as_array().into_iter().flatten())
            .find(|point| point["count"].as_u64() > Some(0))
            .map(|point| point["triggers"].clone())
    });
    assert_eq!(triggers, json!({ "http": 1 }));

    // The record, the App's view, status and organismctl show it.
    assert_eq!(recorded_machine(&bucket, "shop"), json!({ "name": "site" }));
    let url = format!("https://site.{SUFFIX}");
    assert_eq!(
        machine,
        json!({
            "name": "site",
            "state": "serving",
            "url": url,
            "tags": ["tag:organism-app"],
            "pid": events[0]["pid"],
            "restarts": 0,
            "copy": "unavailable",
            "copyError": null,
            "error": null,
        })
    );
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["apps"][0]["machine"], machine);
    assert_eq!(
        status["tailscale"]["dnsName"],
        format!("organism-test.{SUFFIX}")
    );
    // The Primary Worker's address is the URL its Service would have.
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let primary = (app["workers"].as_array().unwrap().iter())
        .find(|worker| worker["script"] == "site")
        .unwrap();
    assert_eq!(primary["service"]["url"], url);
    assert_eq!(primary["service"]["state"], "serving");
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains("MACHINE"), "{printed}");
    assert!(printed.contains("tag:organism-app"), "{printed}");
    let output = daemon.organismctl(&["app", "show", "shop"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    for shown in ["MACHINE", "MACHINE STATE", "MACHINE TAGS", url.as_str()] {
        assert!(printed.contains(shown), "{printed}");
    }

    // A clean stop empties its serve config and stops it.
    let tailscaled = pid(&machine);
    daemon.stop();
    assert!(!process_alive(tailscaled));
    assert_eq!(served_ports(data.path()), BTreeMap::new());
}

/// The App's address leads to the copier, which answers 503, and its machine
/// stays the device it is, also when the copier dies.
#[test]
fn a_machine_stays_up_through_the_copy_of_a_class() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let artifact = daemon.stage(layouts::rooms());
    let commit = json!({
        "workers": [exposed(&artifact, "shop", json!({}))], "defaultScript": "shop",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let machine = wait_machine(&daemon, "shop", "serving");
    let address = layouts::serving(&daemon, "shop");
    layouts::ask(&address, "/fill?room=big&megabytes=20");
    let (ports, blocks) = (served_ports(data.path()), address_blocks(&bucket, "shop"));
    assert!(!blocks.is_empty());
    let events = machine_events(&fake, data.path(), "shop").len();
    let host = machine["dnsName"].as_str().unwrap_or("shop").to_owned();
    let same = || {
        assert_eq!(machine_view(&daemon, "shop"), machine);
        assert_eq!(served_ports(data.path()), ports);
        assert_eq!(address_blocks(&bucket, "shop"), blocks);
        let since = machine_events(&fake, data.path(), "shop").split_off(events);
        for event in &since {
            let name = event["event"].as_str().unwrap();
            assert!(
                !["spawn", "start", "login-interactive", "logout"].contains(&name),
                "{event}"
            );
        }
    };

    for killed in [false, true] {
        let mut stream = layouts::held_export(&daemon, "shop");
        let (status, body) = answer_on(ports["shop"], &host);
        assert_eq!(status, 503, "{body}");
        same();
        if killed {
            let copier = harness::child_pids(daemon.pid()).into_iter().find(|pid| {
                harness::process_args(*pid)
                    .is_some_and(|args| args.iter().any(|arg| arg == "serve"))
            });
            signal(copier.expect("the copier"), libc::SIGKILL);
            // Its last line of the file is cut, and no JSON.
            let lines: Vec<String> = std::iter::from_fn(|| stream.next_line())
                .map(|line| String::from_utf8_lossy(&line).into_owned())
                .filter(|line| line.starts_with("{\"control\":"))
                .collect();
            assert!(
                lines.iter().any(|line| line.contains("SIGKILL")),
                "{lines:?}"
            );
            assert!(
                lines.last().unwrap().contains("\"started\":true"),
                "{lines:?}"
            );
        } else {
            layouts::finish_export(&daemon, &mut stream);
        }
        layouts::serving(&daemon, "shop");
        // The Worker itself answers a path it doesn't know with a 500.
        assert_eq!(answer_on(ports["shop"], &host).0, 500);
        same();
    }
}

#[test]
fn an_app_whose_primary_worker_has_no_address_gets_a_machine_that_serves_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let jobs = exposed(&daemon.stage(worker("jobs")), "jobs", Value::Null);
    let cart = exposed(&daemon.stage(worker("cart")), "cart", json!({}));
    for workers in [json!([jobs, cart]), json!([jobs])] {
        let request = json!({ "workers": workers, "defaultScript": "jobs" });
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        let machine = wait_machine(&daemon, "shop", "joined");
        assert_eq!(machine["name"], "shop");
        assert_eq!(machine["url"], Value::Null);
        assert_eq!(machine["error"], Value::Null);
    }
    assert_closed_once(&fake, data.path());
    assert!(machine_events_named(&fake, data.path(), "shop", "advertise").is_empty());
    assert!(shields_up(data.path(), "shop"));
}

#[test]
fn a_machine_given_another_name_serves_nothing_until_it_has_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    fake.hold_name("shop", true);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let machine = wait_machine(&daemon, "shop", "error");
    let error = machine["error"].as_str().unwrap();
    assert!(error.contains(&format!("shop-1.{SUFFIX}")), "{error}");
    wait_served_ports(data.path(), &["cart"], |_| true);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["workers"][0]["service"]["state"], "error", "{app}");
    assert_closed_once(&fake, data.path());
    assert!(shields_up(data.path(), "shop"));
    let output = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains("shop: machine shop: "), "{printed}");

    // With the name free and the machine removed from the tailnet, it joins
    // again under its own.
    fake.hold_name("shop", false);
    let spawn = &machine_events_named(&fake, data.path(), "shop", "spawn")[0];
    let socket = (spawn["args"].as_array().unwrap().iter())
        .find_map(|arg| arg.as_str().unwrap().strip_prefix("--socket="))
        .unwrap();
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    write!(
        stream,
        "POST /localapi/v0/logout HTTP/1.1\r\nHost: local-tailscaled.sock\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    // At its next retry, whose backoff has grown meanwhile.
    wait_until("the machine to have its name", 2 * RESTART_TIMEOUT, || {
        (machine_view(&daemon, "shop")["state"] == "serving").then_some(())
    });
    wait_served_ports(data.path(), &["cart", "shop"], |_| true);
}

#[test]
fn a_device_of_another_name_finishes_its_logout() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    fake.hold_name("shop", true);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}");
    wait_machine_error(&daemon, "shop", "shop-1.");
    daemon.stop();

    // As an organismd stopped before the logout of a tag change leaves it.
    let marker = machine_data(data.path(), "shop").join("tailscale/organismd-logging-out");
    std::fs::write(&marker, "due").unwrap();
    fake.hold_name("shop", false);
    let daemon = harness.daemon_with(&bucket, config());
    wait_machine(&daemon, "shop", "serving");
    let devices = fake.device_ids();
    assert!(devices.contains_key("shop"), "{devices:?}");
    assert!(!devices.contains_key("shop-1"), "{devices:?}");
    assert!(!marker.exists());
}

#[test]
fn machine_names_conflict_with_every_other_name_on_the_tailnet() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = api_tailnet(&fake, &api, runtime.path(), data.path(), true);
    let daemon = harness.daemon_with(&bucket, app_machines(config));
    running(&daemon, None);
    for app in ["shop", "blog", "news"] {
        daemon.create_app(app);
    }
    let (status, body) = commit_scripts(&daemon, "shop", &["site", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "shop", "serving");

    // Another App takes neither the machine's name nor, for its own machine,
    // a Service's, an App's, the API Service's or the shared node's.
    let refused = |(status, body): (u16, Value), why: &str| {
        assert_eq!(status, 409, "{body}");
        assert!(body.to_string().contains(why), "{why}: {body}");
    };
    refused(
        commit_scripts(&daemon, "blog", &["blog", "site"]),
        "App shop's",
    );
    refused(commit_scripts(&daemon, "blog", &["site"]), "App shop's");
    refused(commit_scripts(&daemon, "blog", &["cart"]), "App shop's");
    refused(commit_scripts(&daemon, "blog", &["news"]), "App news's");
    refused(
        commit_scripts(&daemon, "blog", &[API_SERVICE]),
        "API Service",
    );
    refused(
        commit_scripts(&daemon, "blog", &["organism-test"]),
        "Tailnet node",
    );
    let create = Some(json!({ "name": "site" }));
    refused(
        daemon.request("POST", "/apps", create),
        "the machine of App shop",
    );
    // Nor the name of its own App's Service, when it goes by the App's.
    let jobs = exposed(&daemon.stage(worker("jobs")), "jobs", Value::Null);
    let blog = exposed(&daemon.stage(worker("blog")), "blog", json!({}));
    let request = json!({ "workers": [jobs, blog], "defaultScript": "jobs" });
    refused(
        daemon.request("POST", "/apps/blog/commit", Some(request)),
        "another Worker of this App",
    );
    assert_eq!(recorded_machine(&bucket, "blog"), Value::Null);
    assert!(machine_events(&fake, data.path(), "blog").is_empty());

    // The name is free again once the App is gone.
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let (status, body) = commit_scripts(&daemon, "blog", &["cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "blog", "serving");
}

/// Commits App `name` a `worker(script)` with a Service and its own tags, if
/// any, for each of `workers`, the first its `defaultScript`, with `app_tags`
/// for the whole App unless they are `null`.
fn commit_tags(
    daemon: &Daemon,
    name: &str,
    workers: &[(&str, Option<&str>)],
    app_tags: Value,
) -> (u16, Value) {
    let default = workers[0].0;
    let workers: Vec<Value> = (workers.iter())
        .map(|(script, tag)| {
            let service = tag.map_or(json!({}), |tag| json!({ "tags": [tag] }));
            exposed(&daemon.stage(worker(script)), script, service)
        })
        .collect();
    let mut request = json!({ "workers": workers, "defaultScript": default });
    if !app_tags.is_null() {
        request["appTags"] = app_tags;
    }
    daemon.request("POST", &format!("/apps/{name}/commit"), Some(request))
}

/// Waits until App `name`'s machine serves with exactly `tags`.
fn wait_tagged(daemon: &Daemon, name: &str, tags: Value) -> Value {
    let what = format!("{name}'s machine to serve as {tags}");
    wait_until(&what, 2 * RESTART_TIMEOUT, || {
        let machine = machine_view(daemon, name);
        (machine["state"] == "serving" && machine["tags"] == tags).then_some(machine)
    })
}

#[test]
fn an_apps_tags_change_on_the_machine_it_has() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    daemon.create_app("shop");
    let commit = |daemon: &Daemon, primary: Option<&str>, app_tags: Value| {
        let workers = [("site", primary), ("cart", Some("tag:cart"))];
        let (status, body) = commit_tags(daemon, "shop", &workers, app_tags);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    let logins = || machine_events_named(&fake, data.path(), "shop", "login-interactive");
    let node = machine_data(data.path(), "shop");
    let answer = || through_serve(serve_port(&node), "site");

    // Without tags for the App its machine takes its Primary Worker's; another
    // Worker's stay its Service's.
    commit(&daemon, Some("tag:site"), Value::Null);
    let first = wait_tagged(&daemon, "shop", json!(["tag:site"]));
    wait_advertised(&fake, &["svc:cart"]);
    assert_eq!(service_tags(&api, "svc:cart"), json!(["tag:cart"]));
    let record = || {
        let record = bucket.get("_organism/apps/shop.json").unwrap();
        serde_json::from_str::<Value>(&record).unwrap()
    };
    assert_eq!(record()["deployed"].get("appTags"), None);

    // The App's own log the machine out, which frees its name, and in again as
    // another device of that name. It lets nothing in meanwhile.
    let before = machine_events(&fake, data.path(), "shop").len();
    commit(&daemon, None, json!(["tag:shop", "tag:web", "tag:shop"]));
    let machine = wait_tagged(&daemon, "shop", json!(["tag:shop", "tag:web"]));
    for kept in ["name", "url", "pid", "restarts"] {
        assert_eq!(machine[kept], first[kept], "{kept}");
    }
    assert_eq!(logins().len(), 2);
    assert_ne!(logins()[0]["id"], logins()[1]["id"]);
    assert_eq!(fake.devices(), ["organism-test", "site"]);
    let events = machine_events(&fake, data.path(), "shop").split_off(before);
    let logout = (events.iter().position(|event| event["event"] == "logout")).unwrap();
    assert_eq!(events[logout]["tags"], json!(["tag:site"]));
    assert_eq!(events[logout + 1]["event"], "start", "{events:?}");
    assert_eq!(events[logout + 1]["prefs"]["ShieldsUp"], true);
    let (shields, emptied) = (&events[0], &events[logout - 1]);
    assert_eq!(
        (&shields["event"], &shields["up"]),
        (&json!("shields"), &json!(true))
    );
    assert_eq!(emptied["event"], "serve-config", "{events:?}");
    assert_eq!(
        (&emptied["config"], &emptied["closed"]),
        (&json!({}), &json!(true))
    );
    let keys = api.keys();
    let key = &keys.last().unwrap()["capabilities"]["devices"]["create"];
    assert_eq!(key["tags"], json!(["tag:shop", "tag:web"]));
    assert_eq!(key["ephemeral"], true);
    assert_eq!(answer().0, 200);
    assert_eq!(service_tags(&api, "svc:cart"), json!(["tag:cart"]));
    assert_eq!(
        record()["deployed"]["appTags"],
        json!(["tag:shop", "tag:web"])
    );

    // Another order, or the same tags on the Primary Worker, changes nothing.
    commit(&daemon, None, json!(["tag:web", "tag:shop"]));
    wait_tagged(&daemon, "shop", json!(["tag:shop", "tag:web"]));
    assert_eq!(logins().len(), 2);

    // While no key can be minted for its new tags it stays the device it was,
    // never logged out, and serves nothing; the App's other addresses go on.
    api.fail_keys(usize::MAX);
    commit(&daemon, Some("tag:narrow"), json!(["tag:narrow"]));
    let machine = wait_machine(&daemon, "shop", "error");
    let error = machine["error"].as_str().unwrap();
    assert!(error.contains("take on the tags tag:narrow"), "{error}");
    assert!(error.contains("mint an auth key"), "{error}");
    assert_eq!(machine["tags"], json!(["tag:shop", "tag:web"]));
    wait_served_ports(data.path(), &["cart"], |_| true);
    assert!(shields_up(data.path(), "shop"));
    assert_eq!(answer().0, 503);
    let logouts = || machine_events_named(&fake, data.path(), "shop", "logout").len();
    assert_eq!((logins().len(), logouts()), (2, 1));
    assert_eq!(fake.devices(), ["organism-test", "site"]);

    // So it does after a restart, until it can.
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_machine(&daemon, "shop", "error");
    assert!(shields_up(data.path(), "shop"));
    wait_served_ports(data.path(), &["cart"], |_| true);
    assert_eq!((logins().len(), logouts()), (2, 1));
    api.fail_keys(0);
    wait_tagged(&daemon, "shop", json!(["tag:narrow"]));
    assert_eq!((logins().len(), logouts()), (3, 2));
    assert_eq!(fake.devices(), ["organism-test", "site"]);

    // Without any, it has the Organism's.
    commit(&daemon, None, Value::Null);
    wait_tagged(&daemon, "shop", json!(["tag:organism-app"]));
    assert_eq!(answer().0, 200);
    assert_eq!(api.deletes(), Vec::<String>::new());
}

#[test]
fn a_restart_with_other_app_tags_changes_the_machines_that_use_them() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = |tag: &str| {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.tailscale.as_mut().unwrap()["appTags"] = json!([tag]);
        config
    };
    let mut daemon = harness.daemon_with(&bucket, config("tag:before"));
    running(&daemon, None);
    for (app, tags) in [("shop", Value::Null), ("blog", json!(["tag:blog"]))] {
        daemon.create_app(app);
        let (status, body) = commit_tags(&daemon, app, &[(app, None)], tags);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    }
    wait_tagged(&daemon, "shop", json!(["tag:before"]));
    wait_tagged(&daemon, "blog", json!(["tag:blog"]));

    // An unclean stop leaves the machine serving under its old tags.
    let port = wait_served_ports(data.path(), &["blog", "shop"], |_| true)["shop"];
    daemon.stop();
    leave_serving(data.path(), "shop", port);
    api.fail_keys(usize::MAX);
    let daemon = harness.daemon_with(&bucket, config("tag:after"));
    running(&daemon, None);
    wait_machine(&daemon, "shop", "error");
    wait_tagged(&daemon, "blog", json!(["tag:blog"]));
    wait_served_ports(data.path(), &["blog"], |_| true);
    assert!(shields_up(data.path(), "shop"));
    assert_eq!(fake.devices(), ["blog", "organism-test", "shop"]);

    api.fail_keys(0);
    wait_tagged(&daemon, "shop", json!(["tag:after"]));
    wait_served_ports(data.path(), &["blog", "shop"], |_| true);
    let check_logins = || {
        for (app, count) in [("shop", 2), ("blog", 1)] {
            let logins = machine_events_named(&fake, data.path(), app, "login-interactive");
            assert_eq!(logins.len(), count, "{logins:?}");
        }
        assert_eq!(fake.devices(), ["blog", "organism-test", "shop"]);
    };
    check_logins();

    // A tag that has become organismd's own no longer serves its App.
    let mut daemon = daemon;
    daemon.stop();
    let mut taken = config("tag:after");
    taken.tailscale.as_mut().unwrap()["tags"] = json!(["tag:organism", "tag:blog"]);
    let daemon = harness.daemon_with(&bucket, taken);
    running(&daemon, None);
    let machine = wait_machine(&daemon, "blog", "error");
    let error = machine["error"].as_str().unwrap();
    assert!(error.contains("tag:blog is organismd's own tag"), "{error}");
    wait_served_ports(data.path(), &["shop"], |_| true);
    assert!(shields_up(data.path(), "blog"));
    check_logins();
}

#[test]
fn app_tags_a_machine_cannot_take_are_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let off = || tailnet(&fake, &api, runtime.path(), data.path());
    let refused = |daemon: &Daemon, primary: Option<&str>, tags: Value, named: &str| {
        let (status, body) = commit_tags(daemon, "shop", &[("shop", primary)], tags);
        assert_eq!(status, 400, "{body}");
        assert!(body.to_string().contains(named), "{body}");
    };

    // An App without a machine has nothing to carry them.
    let mut daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    daemon.create_app("shop");
    refused(
        &daemon,
        None,
        json!(["tag:shop"]),
        "appTags: App shop has no machine",
    );
    daemon.stop();

    let mut config = app_machines(off());
    config.api_token = Some("admin-token".to_string());
    let tailscale = config.tailscale.as_mut().unwrap();
    tailscale["apiService"] = json!(API_SERVICE);
    tailscale["apiServiceTags"] = json!(["tag:organism-api"]);
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    refused(&daemon, None, json!([]), "appTags: ");
    refused(&daemon, None, json!(["shop"]), "appTags: ");
    let many: Vec<String> = (0..17).map(|tag| format!("tag:shop-{tag}")).collect();
    refused(
        &daemon,
        None,
        json!(many),
        "appTags: an App takes at most 16 tags, not 17",
    );
    let conflict = "workers[0].service.tags: this Worker is served by App shop's own machine";
    refused(&daemon, Some("tag:other"), json!(["tag:shop"]), conflict);
    assert_eq!(machine_view(&daemon, "shop"), Value::Null);
    // Nor does it take organismd's own, in any case, from either.
    for own in ["tag:extra", "tag:Extra", "tag:organism-api"] {
        let why = format!("{own} is a tag of organismd itself");
        let tags = json!(["tag:shop", own]);
        refused(&daemon, None, tags, &format!("appTags: {why}"));
        let primary = format!("workers[0].service.tags: {why}");
        refused(&daemon, Some(own), Value::Null, &primary);
    }
    assert_eq!(machine_view(&daemon, "shop"), Value::Null);
    let workers = [("shop", Some("tag:shop"))];
    let (status, body) = commit_tags(&daemon, "shop", &workers, json!(["tag:Shop"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_tagged(&daemon, "shop", json!(["tag:shop"]));
}

/// `config` with a Bucket lease that soon lapses once organismd is killed.
fn short_lease(mut config: DaemonConfig) -> DaemonConfig {
    config.lease_ttl_seconds = Some(LEASE_TTL.as_secs());
    config
}

/// Kills an organismd with a [`short_lease`], and every `tailscaled` it leaves
/// behind, and waits until another may take its bucket.
fn kill_past_lease(daemon: &mut Daemon, fake: &FakeTailscaled) {
    daemon.kill();
    for spawn in fake.events() {
        let Some(pid) = spawn["pid"].as_u64().filter(|_| spawn["event"] == "spawn") else {
            continue;
        };
        let statedir = format!("--statedir={}", spawn["statedir"].as_str().unwrap());
        let args = harness::process_args(pid as u32).unwrap_or_default();
        if args.contains(&statedir) {
            signal(pid as u32, libc::SIGKILL);
        }
    }
    thread::sleep(LEASE_TTL + Duration::from_secs(2));
}

fn secrets_identity() -> String {
    use age::secrecy::ExposeSecret as _;
    let identity = age::x25519::Identity::generate().to_string();
    identity.expose_secret().to_string()
}

/// `config` with the secrets identity that App machines' copies are sealed
/// with.
fn copied(mut config: DaemonConfig, identity: &str) -> DaemonConfig {
    config.secrets_identity = Some(identity.to_string());
    config
}

/// The one object that holds the sealed copy of App `app`'s machine.
fn copy_key(bucket: &TestBucket, app: &str) -> Option<String> {
    let mut keys = bucket.keys(&format!("_organism/machines/{app}"));
    assert!(keys.len() < 2, "{keys:?}");
    keys.pop()
}

/// Waits until App `app`'s machine serves and has a sealed copy, which it
/// returns.
fn wait_copy(daemon: &Daemon, bucket: &TestBucket, app: &str) -> Vec<u8> {
    wait_machine(daemon, app, "serving");
    wait_until("the machine's sealed copy", RESTART_TIMEOUT, || {
        (machine_view(daemon, app)["copy"] == "stored").then_some(())
    });
    bucket.get_bytes(&copy_key(bucket, app).unwrap()).unwrap()
}

/// What `tailscaled.state` of App `app`'s machine holds, decoded.
fn machine_state(data: &Path, app: &str) -> BTreeMap<String, String> {
    use base64::Engine as _;
    let path = machine_data(data, app).join("tailscale/tailscaled.state");
    let state: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let decoded = |value: &String| {
        let decoded = base64::engine::general_purpose::STANDARD.decode(value);
        String::from_utf8(decoded.unwrap()).unwrap()
    };
    (state.iter())
        .map(|(key, value)| (key.clone(), decoded(value)))
        .collect()
}

/// The node key in that state.
fn node_key(data: &Path, app: &str) -> String {
    let state = machine_state(data, app);
    let prefs: Value = serde_json::from_str(&state[&state["_current-profile"]]).unwrap();
    let key = prefs["Config"]["PrivateNodeKey"].as_str().unwrap();
    key.to_string()
}

/// Where the `tailscaled` of `data` keeps its Let's Encrypt account's key.
fn account_file(data: &Path) -> PathBuf {
    data.join("tailscale/certs/acme-account.key.pem")
}

/// The shared node's, which every machine below `data` should have too.
fn account_key(data: &Path) -> String {
    std::fs::read_to_string(account_file(data)).unwrap()
}

#[test]
fn every_tailscaled_of_a_data_directory_has_one_acme_account() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    let apps = ["shop", "blog"];
    for app in apps {
        daemon.create_app(app);
    }
    thread::scope(|scope| {
        for app in apps {
            let daemon = &daemon;
            scope.spawn(move || {
                let (status, body) = commit_scripts(daemon, app, &[app]);
                assert_eq!(status, 200, "{body}");
            });
        }
    });
    for app in apps {
        wait_machine(&daemon, app, "serving");
    }
    let shared = account_key(data.path());
    let [shop, blog] = apps.map(|app| machine_data(data.path(), app));
    for data in [data.path(), &shop, &blog] {
        assert!(
            account_key(data) == shared,
            "{} has another",
            data.display()
        );
        let file = account_file(data);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
    }
    let body = shared.lines().nth(1).unwrap();
    assert!(!daemon.logs().contains(body));

    // A key that is there stays, and one that is gone is the shared one again.
    daemon.stop();
    std::fs::write(account_file(&blog), "its own").unwrap();
    std::fs::remove_dir_all(shop.join("tailscale/certs")).unwrap();
    let daemon = harness.daemon_with(&bucket, config());
    for app in apps {
        wait_machine(&daemon, app, "serving");
    }
    assert!(account_key(data.path()) == shared);
    assert!(account_key(&shop) == shared);
    assert_eq!(account_key(&blog), "its own");
}

#[test]
fn a_machine_keeps_its_identity_on_another_host() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    serve_shop(&daemon);
    let sealed = wait_copy(&daemon, &bucket, "shop");
    assert!(sealed.starts_with(b"age-encryption.org/v1"));
    let key = node_key(data.path(), "shop");
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["apps"][0]["machine"]["copy"], "stored");
    let shown = daemon.organismctl(&["app", "show", "shop"]).stdout;
    let shown = String::from_utf8_lossy(&shown).into_owned();
    assert!(shown.contains("MACHINE COPY"), "{shown}");
    let spawn = &machine_events_named(&fake, data.path(), "shop", "spawn")[0];
    let args = spawn["args"].as_array().unwrap();
    assert!(args.contains(&json!("--encrypt-state=false")), "{args:?}");

    // While this one holds the Bucket lease no other restores it.
    let other = TempDir::new().unwrap();
    let refusal = harness.daemon_refusal(&bucket, config(&other));
    let refusal = String::from_utf8_lossy(&refusal.stderr).into_owned();
    assert!(refusal.contains("leased by another"), "{refusal}");
    assert!(!machine_data(other.path(), "shop").exists());
    daemon.stop();

    // Another host has the bucket and the secrets identity, and nothing else.
    let daemon = harness.daemon_with(&bucket, config(&other));
    wait_machine(&daemon, "shop", "serving");
    assert_eq!(node_key(other.path(), "shop"), key);
    assert!(logins(&fake, other.path(), "shop").is_empty());
    let events = machine_events(&fake, other.path(), "shop");
    // Its shields were up from the start, until every other port was closed.
    let shields = (events.iter()).find(|event| event["event"] == "shields");
    let shields = shields.expect("the shields to go down");
    assert_eq!(
        (&shields["up"], &shields["closed"]),
        (&json!(false), &json!(true)),
        "{events:?}"
    );
    let ports = wait_served_ports(other.path(), &["shop"], |_| true);
    assert_eq!(answer_on(ports["shop"], "other.test").0, 200);
    assert_eq!(wait_copy(&daemon, &bucket, "shop"), sealed);
    // The account isn't in the copy: this host has one of its own.
    let account = account_key(other.path());
    assert!(account != account_key(data.path()));
    assert!(account_key(&machine_data(other.path(), "shop")) == account);

    // The key is nowhere in the clear.
    let secret = key.trim_start_matches("privkey:");
    for object in bucket.all_keys() {
        let bytes = bucket.get_bytes(&object).unwrap_or_default();
        let found = bytes
            .windows(secret.len())
            .any(|at| at == secret.as_bytes());
        assert!(!found, "{object} holds the node key");
    }
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    for said in [shown, status.to_string(), app.to_string(), daemon.logs()] {
        assert!(!said.contains(secret), "{said}");
    }
}

#[test]
fn without_a_secrets_identity_a_machine_has_no_copy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let bare = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, bare());
    running(&daemon, None);
    let machine = serve_shop(&daemon);
    assert_eq!(machine["copy"], "unavailable");
    for args in [vec!["status"], vec!["app", "show", "shop"]] {
        let printed = daemon.organismctl(&args).stdout;
        let printed = String::from_utf8_lossy(&printed).into_owned();
        assert!(printed.contains("no copy"), "{printed}");
    }
    assert_eq!(copy_key(&bucket, "shop"), None);
    daemon.stop();

    // With one, the machine that is there gets its copy.
    let daemon = harness.daemon_with(&bucket, config(&data));
    wait_copy(&daemon, &bucket, "shop");
    assert_eq!(logins(&fake, data.path(), "shop"), ["shop"]);
}

#[test]
fn a_machine_starts_once_a_delete_during_its_restore_has_failed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = || {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    wait_copy(&daemon, &bucket, "shop");
    daemon.stop();

    // The bucket doesn't say what the machine's copy is.
    let proxy = harness.proxy();
    proxy.refuse_matching(Some("/_organism/machines/shop"));
    let mut proxied = config();
    proxied.endpoint = Some(proxy.endpoint.clone());
    let started = Instant::now();
    let daemon = harness.daemon_with(&bucket, proxied);
    wait_machine_error(&daemon, "shop", "sealed copy");
    // A delete ends the look for it, and then can't write its tombstone.
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    thread::scope(|scope| {
        let delete = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until("the tombstone to be held", RESTART_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        // Nothing shows that the look woke and ended. Its delays double from
        // 1 s, so the next one ends before as long again as it has run, and 1 s.
        thread::sleep(started.elapsed() + Duration::from_secs(2));
        // organismd sends the dropped request again. The bucket refuses that
        // and answers for the copy from here on.
        proxy.refuse_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
        proxy.release_held();
        let (status, body) = delete.join().unwrap();
        assert_eq!(status, 500, "{body}");
    });
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["deleting"], false, "{app}");
    let spawns = || machine_events_named(&fake, data.path(), "shop", "spawn").len();
    wait_machine(&daemon, "shop", "serving");
    assert_eq!(spawns(), 2);
}

#[test]
fn a_copy_that_cannot_be_used_is_an_error_and_no_machine_joins() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    serve_shop(&daemon);
    daemon.create_app("blog");
    let (status, body) = commit_scripts(&daemon, "blog", &["blog"]);
    assert_eq!(status, 200, "{body}");
    let sealed = wait_copy(&daemon, &bucket, "shop");
    let foreign = wait_copy(&daemon, &bucket, "blog");
    let key = copy_key(&bucket, "shop").unwrap();
    daemon.stop();

    let other = TempDir::new().unwrap();
    let device = fake.device_ids()["shop"].clone();
    for (copy, why) in [
        (b"garbage".to_vec(), "age-decrypt"),
        (foreign, "made for another App"),
    ] {
        bucket.put_bytes(&key, &copy);
        let mut daemon = harness.daemon_with(&bucket, config(&other));
        wait_machine_error(&daemon, "shop", why);
        assert!(
            machine_view(&daemon, "shop")["error"]
                .to_string()
                .contains(&key)
        );
        wait_machine(&daemon, "blog", "serving");
        assert_eq!(bucket.get_bytes(&key).unwrap(), copy);
        daemon.stop();
    }
    bucket.put_bytes(&key, &sealed);
    let mut bare = config(&other);
    bare.secrets_identity = None;
    let mut daemon = harness.daemon_with(&bucket, bare);
    wait_machine_error(&daemon, "shop", "no secrets identity");
    daemon.stop();
    assert!(machine_events(&fake, other.path(), "shop").is_empty());
    assert_eq!(fake.device_ids()["shop"], device);
    assert!(!fake.device_ids().contains_key("shop-1"));

    // A delete can't log it out either, until the copy reads again.
    bucket.put_bytes(&key, b"garbage");
    let daemon = harness.daemon_with(&bucket, config(&other));
    wait_machine_error(&daemon, "shop", "age-decrypt");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    wait_cleanup_error(&daemon, "age-decrypt");
    bucket.put_bytes(&key, &sealed);
    wait_gone(&daemon, "shop");
    assert!(!fake.device_ids().contains_key("shop"));
    assert_eq!(copy_key(&bucket, "shop"), None);
}

#[test]
fn a_delete_on_another_host_logs_the_machine_out_by_its_copy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    serve_shop(&daemon);
    wait_copy(&daemon, &bucket, "shop");
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(outage, "").unwrap();
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    wait_cleanup_error(&daemon, "fake logout outage");
    assert!(copy_key(&bucket, "shop").is_some());
    daemon.stop();

    let other = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, config(&other));
    wait_gone(&daemon, "shop");
    assert_eq!(logins(&fake, other.path(), "shop"), ["-shop"]);
    assert!(!fake.device_ids().contains_key("shop"));
    assert_eq!(copy_key(&bucket, "shop"), None);
    assert!(!machine_data(other.path(), "shop").exists());
}

#[test]
fn a_rename_cut_short_ends_as_one_machine_on_another_host() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    daemon.create_app("shop");
    let commit = |daemon: &Daemon, script: &str| {
        let (status, body) = commit_scripts(daemon, "shop", &[script]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    commit(&daemon, "site");
    let sealed = wait_copy(&daemon, &bucket, "shop");
    let key = copy_key(&bucket, "shop").unwrap();
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    commit(&daemon, "cart");
    wait_machine_error(&daemon, "shop", "fake logout outage");
    assert_ne!(bucket.get_bytes(&key).unwrap(), sealed);
    daemon.stop();
    assert!(fake.device_ids().contains_key("site"));

    // The copy has the old machine log out on a host without its state too.
    let other = TempDir::new().unwrap();
    let mut daemon = harness.daemon_with(&bucket, config(&other));
    wait_copy(&daemon, &bucket, "shop");
    assert_eq!(logins(&fake, other.path(), "shop"), ["-site", "cart"]);
    assert!(!fake.device_ids().contains_key("site"));
    daemon.stop();

    // The new one has the copy from here on.
    let third = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, config(&third));
    assert_eq!(wait_machine(&daemon, "shop", "serving")["name"], "cart");
    assert!(logins(&fake, third.path(), "shop").is_empty());
}

#[test]
fn a_host_the_organism_comes_back_to_takes_the_newer_copy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    daemon.create_app("shop");
    let commit = |daemon: &Daemon, script: &str| {
        let (status, body) = commit_scripts(daemon, "shop", &[script]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    commit(&daemon, "site");
    wait_copy(&daemon, &bucket, "shop");
    daemon.stop();

    // Another host renames the machine.
    let other = TempDir::new().unwrap();
    let mut daemon = harness.daemon_with(&bucket, config(&other));
    wait_machine(&daemon, "shop", "serving");
    commit(&daemon, "cart");
    wait_until("the new name", RESTART_TIMEOUT, || {
        (machine_view(&daemon, "shop")["name"] == "cart").then_some(())
    });
    let sealed = wait_copy(&daemon, &bucket, "shop");
    daemon.stop();

    // The first one still holds the old machine, which it doesn't bring back.
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    assert_eq!(wait_machine(&daemon, "shop", "serving")["name"], "cart");
    assert_eq!(logins(&fake, data.path(), "shop"), ["site"]);
    assert_eq!(
        node_key(data.path(), "shop"),
        node_key(other.path(), "shop")
    );
    assert_eq!(wait_copy(&daemon, &bucket, "shop"), sealed);
    daemon.stop();

    // Nor does it log out an earlier App's machine in place of this one's.
    let owner = machine_data(other.path(), "shop").join("tailscale/organismd-app.json");
    std::fs::write(&owner, json!({ "created": 1, "name": "cart" }).to_string()).unwrap();
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(outage, "").unwrap();
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    wait_machine(&daemon, "shop", "serving");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config(&other));
    daemon.wait_for_log("restoring its machine cart", JOIN_TIMEOUT);
    wait_gone(&daemon, "shop");
    assert!(!fake.device_ids().contains_key("cart"));
}

#[test]
fn a_late_write_of_a_retired_copy_changes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let proxy = harness.proxy();
    proxy.hold_first_matching(&format!("PUT /{}/_organism/machines/", bucket.name));
    let mut config = config(&data);
    config.endpoint = Some(proxy.endpoint.clone());
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    serve_shop(&daemon);
    wait_until("the first copy to be under way", RESTART_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    let (status, body) = commit_scripts(&daemon, "shop", &["cart"]);
    assert_eq!(status, 200, "{body}");
    wait_machine_error(&daemon, "shop", "fake logout outage");
    // Nothing but the late write reaches the copy from here on.
    let machines = format!("PUT /{}/_organism/machines/", bucket.name);
    proxy.refuse_matching(Some(&machines));
    let key = copy_key(&bucket, "shop").unwrap();
    let held = bucket.get_bytes(&key).unwrap();
    let answers = proxy.forwarded_answers();
    proxy.forward_held();
    wait_until("the late write's answer", RESTART_TIMEOUT, || {
        (proxy.forwarded_answers() > answers).then_some(())
    });
    assert_eq!(bucket.get_bytes(&key).unwrap(), held);
}

#[test]
fn a_tag_change_replaces_the_sealed_copy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    serve_shop(&daemon);
    let sealed = wait_copy(&daemon, &bucket, "shop");
    let old = node_key(data.path(), "shop");

    // Without a key for the new tags it keeps its device and its copy.
    api.fail_keys(usize::MAX);
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}");
    wait_machine_error(&daemon, "shop", "mint an auth key");
    assert_eq!(
        bucket
            .get_bytes(&copy_key(&bucket, "shop").unwrap())
            .unwrap(),
        sealed
    );
    assert_eq!(machine_view(&daemon, "shop")["copy"], "stored");
    assert_eq!(logins(&fake, data.path(), "shop"), ["shop"]);

    api.fail_keys(0);
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    assert_ne!(wait_copy(&daemon, &bucket, "shop"), sealed);
    let new = node_key(data.path(), "shop");
    assert_ne!(new, old);
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
    daemon.stop();

    let other = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, config(&other));
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    assert_eq!(node_key(other.path(), "shop"), new);
    assert!(logins(&fake, other.path(), "shop").is_empty());
}

/// Kills organismd during a tag change, before or after the old device has
/// logged out, and starts it again on its data directory or on an empty one.
fn cut_a_tag_change_short(logged_out: bool, elsewhere: bool) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.lease_ttl_seconds = Some(LEASE_TTL.as_secs());
        copied(config, &identity)
    };
    let proxy = harness.proxy();
    let mut first = config(&data);
    first.endpoint = Some(proxy.endpoint.clone());
    let mut daemon = harness.daemon_with(&bucket, first);
    running(&daemon, None);
    serve_shop(&daemon);
    wait_copy(&daemon, &bucket, "shop");
    let old = fake.device_ids()["shop"].clone();

    // The copy is marked before the logout and cleared after it.
    let machines = format!("PUT /{}/_organism/machines/", bucket.name);
    proxy.hold_first_response_matching(&machines);
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}");
    wait_until("the copy to be marked", RESTART_TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    assert_eq!(fake.device_ids()["shop"], old);
    if logged_out {
        proxy.hold_first_matching(&machines);
        proxy.forward_held_response();
        wait_until("the copy to be cleared", RESTART_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        assert!(!fake.device_ids().contains_key("shop"));
    }
    kill_past_lease(&mut daemon, &fake);

    let other = TempDir::new().unwrap();
    let data = if elsewhere { &other } else { &data };
    let daemon = harness.daemon_with(&bucket, config(data));
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    wait_copy(&daemon, &bucket, "shop");
    let devices = fake.device_ids();
    let shops: Vec<_> = (devices.iter())
        .filter(|(name, _)| name.starts_with("shop"))
        .collect();
    assert_eq!(shops.len(), 1, "{devices:?}");
    assert_eq!(shops[0].0, "shop");
    assert_ne!(*shops[0].1, old);
}

#[test]
fn a_device_being_given_up_never_serves_on_another_host() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir, tag: &str| {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.tailscale.as_mut().unwrap()["appTags"] = json!([tag]);
        config.lease_ttl_seconds = Some(LEASE_TTL.as_secs());
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data, "tag:before"));
    running(&daemon, None);
    serve_shop(&daemon);
    wait_copy(&daemon, &bucket, "shop");
    let old = fake.device_ids()["shop"].clone();
    daemon.stop();

    // Killed once the copy says the machine gives its device up.
    let proxy = harness.proxy();
    proxy.hold_first_response_matching(&format!("PUT /{}/_organism/machines/", bucket.name));
    let mut changed = config(&data, "tag:after");
    changed.endpoint = Some(proxy.endpoint.clone());
    let mut daemon = harness.daemon_with(&bucket, changed);
    wait_until("the copy to be marked", RESTART_TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    kill_past_lease(&mut daemon, &fake);
    assert_eq!(fake.device_ids()["shop"], old);

    // Without the secrets identity it can't be used, as any copy.
    let other = TempDir::new().unwrap();
    let mut bare = config(&other, "tag:before");
    bare.secrets_identity = None;
    let mut daemon = harness.daemon_with(&bucket, bare);
    wait_machine_error(&daemon, "shop", "no secrets identity");
    assert!(machine_events(&fake, other.path(), "shop").is_empty());
    daemon.stop();

    // The old device has the tags wanted now, and is logged out all the same.
    let daemon = harness.daemon_with(&bucket, config(&other, "tag:before"));
    wait_tagged(&daemon, "shop", json!(["tag:before"]));
    assert_eq!(logins(&fake, other.path(), "shop"), ["-shop", "shop"]);
    assert_ne!(fake.device_ids()["shop"], old);
    assert!(!fake.device_ids().contains_key("shop-1"));
    let events = machine_events(&fake, other.path(), "shop");
    let logout = (events.iter().position(|event| event["event"] == "logout")).unwrap();
    assert!(
        (events[..logout].iter()).all(|event| event["event"] != "shields" || event["up"] == true),
        "{events:?}"
    );
}

#[test]
fn a_tag_change_cut_short_before_the_logout_ends_as_one_device() {
    cut_a_tag_change_short(false, false);
    cut_a_tag_change_short(false, true);
}

#[test]
fn a_tag_change_cut_short_after_the_logout_ends_as_one_device() {
    cut_a_tag_change_short(true, false);
    cut_a_tag_change_short(true, true);
}

#[test]
fn a_copy_of_a_device_the_tailnet_dropped_joins_afresh() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let mut daemon = harness.daemon_with(&bucket, config(&data));
    running(&daemon, None);
    serve_shop(&daemon);
    let sealed = wait_copy(&daemon, &bucket, "shop");
    let key = node_key(data.path(), "shop");
    daemon.stop();
    fake.hold_name("shop", false);

    let other = TempDir::new().unwrap();
    let daemon = harness.daemon_with(&bucket, config(&other));
    daemon.wait_for_log("no longer has the device", JOIN_TIMEOUT);
    let machine = wait_machine(&daemon, "shop", "serving");
    assert_eq!(machine["url"], format!("https://shop.{SUFFIX}"));
    assert_eq!(logins(&fake, other.path(), "shop"), ["shop"]);
    assert_ne!(node_key(other.path(), "shop"), key);
    assert_ne!(wait_copy(&daemon, &bucket, "shop"), sealed);
}

#[test]
fn a_copy_that_cannot_be_stored_is_retried_and_holds_nothing_up() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let identity = secrets_identity();
    let config = |data: &TempDir| {
        let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        copied(config, &identity)
    };
    let proxy = harness.proxy();
    proxy.refuse_matching(Some(&format!("PUT /{}/_organism/machines/", bucket.name)));
    let mut config = config(&data);
    config.endpoint = Some(proxy.endpoint.clone());
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    serve_shop(&daemon);
    wait_until("the failed copy", RESTART_TIMEOUT, || {
        let machine = machine_view(&daemon, "shop");
        (machine["copyError"].is_string()).then(|| {
            assert_eq!(machine["copy"], "pending");
            assert_eq!(machine["state"], "serving");
            assert_eq!(machine["error"], Value::Null);
        })
    });
    let printed = daemon.organismctl(&["status"]).stdout;
    let printed = String::from_utf8_lossy(&printed).into_owned();
    assert!(printed.contains("no sealed copy: "), "{printed}");
    proxy.refuse_matching(None);
    wait_copy(&daemon, &bucket, "shop");
    assert_eq!(machine_view(&daemon, "shop")["copyError"], Value::Null);
}

/// Waits until App `name`'s machine is in `error` for `why`.
fn wait_machine_error(daemon: &Daemon, name: &str, why: &str) {
    wait_until("the machine to fail", RESTART_TIMEOUT, || {
        let machine = machine_view(daemon, name);
        (machine["state"] == "error" && machine["error"].to_string().contains(why)).then_some(())
    });
}

/// Whether the shared node serves or advertises svc:`name`.
fn shared_node_has(fake: &FakeTailscaled, data: &Path, name: &str) -> bool {
    let service = format!("svc:{name}");
    let serving = std::fs::read_to_string(serving_file(data)).unwrap();
    let serving: Value = serde_json::from_str(&serving).unwrap();
    serving["config"]["Services"].get(&service).is_some() || advertised(fake).contains(&service)
}

/// The names of the devices that App `name`'s machine logged in as, and out
/// of again, oldest first.
fn logins(fake: &FakeTailscaled, data: &Path, name: &str) -> Vec<String> {
    (machine_events(fake, data, name).iter())
        .filter_map(|event| match event["event"].as_str()? {
            "start" => Some(event["prefs"]["Hostname"].as_str()?.to_string()),
            "logout" => Some(format!("-{}", event["name"].as_str()?)),
            _ => None,
        })
        .collect()
}

#[test]
fn an_app_with_services_converts_at_its_next_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let off = || tailnet(&fake, &api, runtime.path(), data.path());
    let mut daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    for (app, scripts) in [("shop", vec!["shop", "cart"]), ("blog", vec!["blog"])] {
        daemon.create_app(app);
        let (status, body) = commit_scripts(&daemon, app, &scripts);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    }
    let all = ["svc:blog", "svc:cart", "svc:shop"];
    wait_advertised(&fake, &all);
    let url = app_view(&daemon, "shop")["workers"][0]["service"]["url"].clone();
    daemon.stop();

    // The setting alone changes nothing, nor does a Commit that is refused or
    // whose candidate fails.
    let daemon = harness.daemon_with(&bucket, app_machines(off()));
    running(&daemon, None);
    wait_advertised(&fake, &all);
    let unchanged = |ports: &BTreeMap<String, u16>| {
        assert_eq!(&served_ports(data.path()), ports);
        assert!(api.deletes().is_empty(), "{:?}", api.deletes());
        assert_eq!(recorded_machine(&bucket, "shop"), Value::Null);
        assert!(machine_events(&fake, data.path(), "shop").is_empty());
        let answer = answer_on(ports["shop"], &format!("shop.{SUFFIX}"));
        assert_eq!(answer, (200, format!("shop shop.{SUFFIX}")));
    };
    let ports = wait_served_ports(data.path(), &["blog", "cart", "shop"], |_| true);
    unchanged(&ports);
    let workers = [("shop", None), ("cart", None)];
    let (status, body) = commit_tags(&daemon, "shop", &workers, json!(["tag:extra"]));
    assert_eq!(status, 400, "{body}");
    unchanged(&ports);
    let mut broken = worker("shop");
    broken["module"]["content"] = json!("throw new Error('broken');");
    let request = json!({
        "workers": [exposed(&daemon.stage(broken), "shop", json!({}))],
        "defaultScript": "shop",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert!(status >= 400, "{body}");
    unchanged(&ports);

    // The next Commit frees the name before the machine joins under it, and
    // the URL stays.
    let cart = api.service("svc:cart").unwrap();
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let machine = wait_machine(&daemon, "shop", "serving");
    assert_eq!((&machine["name"], &machine["url"]), (&json!("shop"), &url));
    assert_eq!(
        app_view(&daemon, "shop")["workers"][0]["service"]["url"],
        url
    );
    assert_eq!(api.deletes(), ["svc:shop"]);
    assert!(api.service("svc:shop").is_none());
    wait_advertised(&fake, &["svc:blog", "svc:cart"]);
    let events = fake.events();
    let shared = data.path().join("tailscale").display().to_string();
    let withdrawn = (events.iter())
        .position(|event| {
            let served = event["event"] == "serve-config" && event["statedir"] == shared.as_str();
            served && !names(event, "svc:shop") && names(event, "svc:cart")
        })
        .expect("a serve config without svc:shop");
    let joined = (events.iter())
        .position(|event| event["event"] == "start" && event["prefs"]["Hostname"] == "shop")
        .expect("the machine's login");
    assert!(withdrawn < joined, "{events:?}");

    // The App's other Worker, and the App not Committed yet, keep theirs.
    assert_eq!(api.service("svc:cart").unwrap(), cart);
    assert_eq!(recorded_machine(&bucket, "blog"), Value::Null);
    let ports = wait_served_ports(data.path(), &["blog", "cart", "shop"], |_| true);
    for name in ["blog", "cart", "shop"] {
        let answer = answer_on(ports[name], &format!("{name}.{SUFFIX}"));
        assert_eq!(answer, (200, format!("{name} {name}.{SUFFIX}")));
    }
    assert_eq!(api.clashes(), [""; 0]);
}

#[test]
fn a_cut_conversion_serves_nothing_and_finishes_after_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let off = || short_lease(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    deploy(&daemon, "shop");
    wait_advertised(&fake, &["svc:shop"]);
    daemon.stop();

    let mut daemon = harness.daemon_with(&bucket, app_machines(off()));
    running(&daemon, None);
    wait_advertised(&fake, &["svc:shop"]);
    api.fail_deletes(1000);
    commit_served(&daemon, "shop", worker("shop"));
    let stuck = |daemon: &Daemon| {
        wait_machine_error(daemon, "shop", "fake deletion outage");
        assert!(!shared_node_has(&fake, data.path(), "shop"));
        assert!(logins(&fake, data.path(), "shop").is_empty());
    };
    stuck(&daemon);
    let record = bucket.get("_organism/apps/shop.json").unwrap();

    // Only the record says what is left to do.
    kill_past_lease(&mut daemon, &fake);
    std::fs::remove_dir_all(machine_data(data.path(), "shop").join("tailscale")).unwrap();
    let daemon = harness.daemon_with(&bucket, app_machines(off()));
    stuck(&daemon);
    assert_eq!(bucket.get("_organism/apps/shop.json").unwrap(), record);
    api.fail_deletes(0);
    wait_machine(&daemon, "shop", "serving");
    assert_eq!(api.deletes(), ["svc:shop"]);
    assert_eq!(logins(&fake, data.path(), "shop"), ["shop"]);
    assert_eq!(api.clashes(), [""; 0]);
}

#[test]
fn a_service_of_someone_elses_keeps_a_machine_from_its_name() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    api.put_service(json!({ "name": "svc:shop", "comment": "mine", "ports": ["tcp:443"] }));
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine_error(
        &daemon,
        "shop",
        "svc:shop is a Tailscale Service organismd didn't",
    );
    assert!(logins(&fake, data.path(), "shop").is_empty());
    assert!(api.deletes().is_empty());
    api.remove_service("svc:shop");
    wait_machine(&daemon, "shop", "serving");
}

#[test]
fn a_commit_that_changes_the_primary_worker_renames_the_machine() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || {
        short_lease(app_machines(tailnet(
            &fake,
            &api,
            runtime.path(),
            data.path(),
        )))
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    daemon.create_app("shop");
    daemon.create_app("blog");
    let commit = |daemon: &Daemon, app: &str, scripts: &[&str], default: &str| {
        let (status, body) = commit_in_order(daemon, app, scripts, default);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    let answers = |daemon: &Daemon| {
        let ports = wait_served_ports(data.path(), &["cart", "site"], |_| true);
        for name in ["cart", "site"] {
            let answer = answer_on(ports[name], "other.test");
            assert_eq!(
                answer,
                (200, format!("{name} other.test")),
                "{}",
                daemon.logs()
            );
        }
    };
    commit(&daemon, "shop", &["site", "cart"], "site");
    wait_machine(&daemon, "shop", "serving");
    wait_advertised(&fake, &["svc:cart"]);

    commit(&daemon, "shop", &["site", "cart"], "cart");
    let machine = wait_machine(&daemon, "shop", "serving");
    assert_eq!(machine["name"], "cart");
    assert_eq!(
        logins(&fake, data.path(), "shop"),
        ["site", "-site", "cart"]
    );
    wait_advertised(&fake, &["svc:site"]);
    answers(&daemon);

    // While the old name can't be given up, nothing takes it, neither App's
    // new name serves, and a restart goes on.
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    commit(&daemon, "shop", &["site"], "site");
    let stuck = |daemon: &Daemon| {
        wait_machine_error(daemon, "shop", "fake logout outage");
        let machine = machine_view(daemon, "shop");
        assert_eq!(
            (&machine["name"], &machine["pid"]),
            (&json!("site"), &Value::Null)
        );
        assert!(served_ports(data.path()).is_empty());
    };
    stuck(&daemon);
    commit(&daemon, "blog", &["blog", "cart"], "blog");
    wait_machine(&daemon, "blog", "serving");
    wait_until("svc:cart to wait", RESTART_TIMEOUT, || {
        let cart = app_view(&daemon, "blog")["workers"][1]["service"].clone();
        (cart["state"] == "defining" && cart["error"].to_string().contains("machine named cart"))
            .then_some(())
    });
    // Nor does another rename start over.
    commit(&daemon, "shop", &["shop"], "shop");
    kill_past_lease(&mut daemon, &fake);
    let daemon = harness.daemon_with(&bucket, config());
    wait_machine_error(&daemon, "shop", "fake logout outage");
    assert!(api.service("svc:cart").is_none());
    std::fs::remove_file(&outage).unwrap();
    wait_until("the machine to have its name", 2 * RESTART_TIMEOUT, || {
        let machine = machine_view(&daemon, "shop");
        (machine["state"] == "serving" && machine["name"] == "shop").then_some(())
    });
    wait_advertised(&fake, &["svc:cart"]);
    let names = logins(&fake, data.path(), "shop");
    assert_eq!(names[names.len() - 2..], ["-cart", "shop"], "{names:?}");
    // Its state directory is a new one.
    let machine = machine_data(data.path(), "shop");
    assert!(account_key(&machine) == account_key(data.path()));
    assert_eq!(api.clashes(), [""; 0]);
}

#[test]
fn a_delete_during_a_rename_frees_both_names() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["site"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "shop", "serving");
    let state_dir = machine_data(data.path(), "shop").join("tailscale");
    let outage = state_dir.join("fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    let (status, body) = commit_scripts(&daemon, "shop", &["cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine_error(&daemon, "shop", "fake logout outage");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    std::fs::remove_file(&outage).unwrap();
    wait_gone(&daemon, "shop");
    assert!(!state_dir.exists());
    let last = logins(&fake, data.path(), "shop").pop();
    assert_eq!(last.as_deref(), Some("-site"));
    // Nothing of the rename is left for an App created again.
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert!(
        !machine_view(&daemon, "shop")["error"]
            .to_string()
            .contains("logout")
    );
    wait_machine(&daemon, "shop", "serving");
    daemon.create_app("blog");
    let (status, body) = commit_scripts(&daemon, "blog", &["site", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "blog", "serving");
    wait_advertised(&fake, &["svc:cart"]);
    assert_eq!(api.clashes(), [""; 0]);
}

/// Has App `app`'s stopped machine, named as the App, still serve `port`, as
/// after an unclean stop.
fn leave_serving(data: &Path, app: &str, port: u16) {
    let path = serving_file(&machine_data(data, app));
    let mut serving: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    serving["config"] = json!({
        "TCP": { "443": { "HTTPS": true } },
        "Web": { (format!("{app}.{SUFFIX}:443")): {
            "Handlers": { "/": { "Proxy": format!("http://127.0.0.1:{port}") } },
        } },
    });
    serving["shieldsUp"] = json!(false);
    std::fs::write(&path, serving.to_string()).unwrap();
    let ports = machine_data(data, app).join("tailscale/organismd-ports.json");
    std::fs::write(ports, json!([port]).to_string()).unwrap();
}

#[test]
fn a_machine_lets_nothing_in_until_what_it_served_before_is_cleared() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // shop's Port block and address block, and one more.
    let first = harness::free_blocks(3);
    let config = || {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.port_range = Some((first, first + 11));
        config
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "shop", "serving");
    let block = |port: u16| first + (port - first) / 4 * 4;
    let held = [
        block(port(&daemon, "shop") as u16),
        address_blocks(&bucket, "shop")[0],
    ];
    let spare = (0..3)
        .map(|block| first + 4 * block)
        .find(|block| !held.contains(block))
        .unwrap();
    daemon.stop();
    assert!(shields_up(data.path(), "shop"));

    // An unclean stop left it serving the spare block, and the tailnet has
    // dropped the device since, so it has to log in, which fails at first.
    leave_serving(data.path(), "shop", spare);
    let node = machine_data(data.path(), "shop").join("tailscale/tailscaled.state");
    std::fs::remove_file(node).unwrap();
    fake.hold_name("shop", false);
    let before = machine_events(&fake, data.path(), "shop").len();
    api.fail_keys(usize::MAX);
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_machine(&daemon, "shop", "error");
    assert!(shields_up(data.path(), "shop"));
    let create = || daemon.request("POST", "/apps", Some(json!({ "name": "blog" })));
    let (status, body) = create();
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("no free port block"), "{body}");

    api.fail_keys(0);
    wait_until("the machine to serve", 2 * RESTART_TIMEOUT, || {
        (machine_view(&daemon, "shop")["state"] == "serving").then_some(())
    });
    let events = machine_events(&fake, data.path(), "shop").split_off(before);
    let steps: Vec<_> = (events.iter())
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        [
            "spawn",
            "shields",
            "start",
            "login-interactive",
            "serve-config",
            "serve-config",
            "serve-config",
            "serve-config",
            "serve-config",
            "shields",
        ]
    );
    assert_eq!(events[1]["up"], true);
    assert_eq!(events[2]["prefs"]["ShieldsUp"], true);
    // Port 443 stops serving, then answers nothing, before it serves again.
    assert_eq!(events[4]["config"], json!({ "TCP": "65534 ports" }));
    assert_eq!(events[5]["config"], json!({}));
    assert_eq!(events[5]["closed"], true);
    assert_eq!(events[8]["closed"], true);
    assert_eq!(events[9]["up"], false);
    let (status, body) = create();
    assert_eq!(status, 201, "{body}");
}

#[test]
fn no_app_gets_a_new_port_while_a_machine_has_lost_the_list_of_its_own() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    for app in ["shop", "docs"] {
        daemon.create_app(app);
        let (status, body) = commit_scripts(&daemon, app, &[app]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        wait_machine(&daemon, app, "serving");
    }
    let docs = address_blocks(&bucket, "docs");
    let list = machine_data(data.path(), "shop").join("tailscale/organismd-ports.json");
    let node = machine_data(data.path(), "shop").join("tailscale/tailscaled.state");
    let create = |daemon: &Daemon, name: &str| {
        daemon.request("POST", "/apps", Some(json!({ "name": name })))
    };

    for (lost, name) in [(Some("[2000"), "blog"), (None, "wiki")] {
        let held = port(&daemon, "docs") as u16;
        daemon.stop();
        assert_eq!(std::fs::read_to_string(&list).unwrap(), "[]");
        // docs, restored before shop, can't go back to its slot.
        let squatter = std::net::TcpListener::bind(("127.0.0.1", held)).unwrap();
        match lost {
            Some(torn) => std::fs::write(&list, torn).unwrap(),
            None => std::fs::remove_file(&list).unwrap(),
        }
        // It has to log in before it shows what it serves, and can't yet.
        std::fs::remove_file(&node).unwrap();
        fake.hold_name("shop", false);
        api.fail_keys(usize::MAX);
        daemon = harness.daemon_with(&bucket, config());
        running(&daemon, None);
        wait_machine(&daemon, "shop", "error");
        let refused = wait_until("docs to be refused a new block", RESTART_TIMEOUT, || {
            app_view(&daemon, "docs")["startError"]
                .as_str()
                .map(str::to_string)
        });
        assert!(
            refused.contains("whose last ports are unknown"),
            "{refused}"
        );
        drop(squatter);
        wait_until("docs to start in its slot", RESTART_TIMEOUT, || {
            let docs = app_view(&daemon, "docs");
            (docs["startError"].is_null() && docs["instances"][0]["publicPort"] == held)
                .then_some(())
        });
        let (status, body) = create(&daemon, name);
        assert_eq!(status, 409, "{body}");
        let refused = body.to_string();
        assert!(
            refused.contains("whose last ports are unknown"),
            "{refused}"
        );
        assert!(!refused.contains("shop"), "{refused}");

        // An App that keeps its ports still Rolls, the stuck one too.
        for app in ["docs", "shop"] {
            let (status, body) = commit_scripts(&daemon, app, &[app]);
            assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        }
        assert_eq!(address_blocks(&bucket, "docs"), docs);

        api.fail_keys(0);
        wait_until("the machine to serve", 2 * RESTART_TIMEOUT, || {
            (machine_view(&daemon, "shop")["state"] == "serving").then_some(())
        });
        let (status, body) = create(&daemon, name);
        assert_eq!(status, 201, "{body}");
    }
}

/// Waits until App `name`, being deleted, is gone.
fn wait_gone(daemon: &Daemon, name: &str) {
    wait_until("the delete to finish", 2 * RESTART_TIMEOUT, || {
        (daemon.request("GET", &format!("/apps/{name}"), None).0 == 404).then_some(())
    });
}

/// Creates App shop with one Worker and waits until its machine serves it.
fn serve_shop(daemon: &Daemon) -> Value {
    daemon.create_app("shop");
    let (status, body) = commit_scripts(daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(daemon, "shop", "serving")
}

/// Waits until the cleanup of App shop's delete has failed for `why`.
fn wait_cleanup_error(daemon: &Daemon, why: &str) {
    wait_until("the cleanup to fail", 2 * RESTART_TIMEOUT, || {
        let error = app_view(daemon, "shop")["cleanupError"].to_string();
        error.contains(why).then_some(())
    });
}

#[test]
fn a_deleted_apps_machine_logs_out_and_frees_its_name() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    let tailscaled = pid(&serve_shop(&daemon));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(!process_alive(tailscaled));
    assert!(!machine_data(data.path(), "shop").exists());
    assert_eq!(recorded_machine(&bucket, "shop"), Value::Null);

    // It let nothing in and served nothing before it logged out, once, and
    // that was the last it did.
    let events = machine_events(&fake, data.path(), "shop");
    let steps: Vec<_> = (events.iter().rev().take(4).rev())
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        ["shields", "serve-config", "serve-config", "logout"],
        "{events:?}"
    );
    let last = &events[events.len() - 4..];
    assert_eq!(last[0]["up"], true);
    assert_eq!(
        (&last[2]["config"], &last[2]["closed"]),
        (&json!({}), &json!(true))
    );
    assert_eq!(last[3]["name"], "shop");

    // Created again, it is a new device with the same name.
    serve_shop(&daemon);
    let starts = machine_events_named(&fake, data.path(), "shop", "start");
    assert_eq!(starts.len(), 2, "{starts:?}");
    let served = wait_served_ports(data.path(), &["shop"], |_| true);
    assert_eq!(
        answer_on(served["shop"], "other.test"),
        (200, "shop other.test".to_string())
    );
}

#[test]
fn a_delete_during_a_machines_login_frees_its_name_too() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    fake.delay_logins(Duration::from_secs(4));
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_until("the login", RESTART_TIMEOUT, || {
        let logins = machine_events_named(&fake, data.path(), "shop", "login-interactive");
        (!logins.is_empty()).then_some(())
    });
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let logouts = machine_events_named(&fake, data.path(), "shop", "logout");
    assert_eq!(logouts.len(), 1, "{logouts:?}");
    assert_eq!(logouts[0]["name"], "shop");
    serve_shop(&daemon);
}

#[test]
fn a_delete_during_a_tag_change_logs_out_after_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    serve_shop(&daemon);
    let logins = || machine_events_named(&fake, data.path(), "shop", "login-interactive").len();
    let before = logins();
    fake.delay_logins(Duration::from_secs(4));
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_until("the login", RESTART_TIMEOUT, || {
        (logins() > before).then_some(())
    });
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let logouts = machine_events_named(&fake, data.path(), "shop", "logout");
    assert_eq!(logouts.len(), 2, "{logouts:?}");
    assert_eq!(logouts[1]["tags"], json!(["tag:late"]), "{logouts:?}");
    assert_eq!(fake.devices(), ["organism-test"]);
    serve_shop(&daemon);
}

#[test]
fn a_clean_stop_during_a_tag_change_leaves_one_device() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    let logins = || machine_events_named(&fake, data.path(), "shop", "login-interactive").len();
    fake.delay_logins(Duration::from_secs(4));
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_until("the login", RESTART_TIMEOUT, || {
        (logins() == 2).then_some(())
    });
    daemon.stop();
    fake.stop_delaying_logins();
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    assert_eq!(logins(), 2);
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
}

#[test]
fn no_login_starts_during_a_clean_stop() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    let events = |name: &str| machine_events_named(&fake, data.path(), "shop", name).len();
    let minting = |count: usize| {
        wait_until("a key to be asked for", RESTART_TIMEOUT, || {
            (api.keys().len() == count).then_some(())
        });
    };

    // Longer than the Instances take to drain first, and less than the stop
    // waits for a login.
    let slow = Duration::from_secs(8);

    // Stopped while a key for its first join is minted.
    api.delay_keys(slow);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    minting(2);
    daemon.stop();
    assert_eq!((events("start"), events("login-interactive")), (0, 0));
    assert_eq!(fake.devices(), ["organism-test"]);

    // And for a tag change, which then hasn't logged it out either.
    api.delay_keys(Duration::ZERO);
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_machine(&daemon, "shop", "serving");
    api.delay_keys(slow);
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    minting(4);
    daemon.stop();
    assert_eq!((events("logout"), events("login-interactive")), (0, 1));

    api.delay_keys(Duration::ZERO);
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    assert_eq!((events("logout"), events("login-interactive")), (1, 2));
    assert_eq!(fake.devices(), ["organism-test", "shop"]);

    // Nor once the logout is done, if that took until the stop.
    let delay = machine_data(data.path(), "shop").join("tailscale/fake-logout-delay-ms");
    std::fs::write(&delay, slow.as_millis().to_string()).unwrap();
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:last"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_until("the logout", RESTART_TIMEOUT, || {
        (events("logout") == 2).then_some(())
    });
    daemon.stop();
    assert_eq!(events("login-interactive"), 2);
    assert_eq!(fake.devices(), ["organism-test"]);

    std::fs::remove_file(&delay).unwrap();
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_tagged(&daemon, "shop", json!(["tag:last"]));
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
}

#[test]
fn a_second_tag_change_during_the_first_follows_at_once() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    serve_shop(&daemon);
    let events = |name: &str| machine_events_named(&fake, data.path(), "shop", name);
    let delay = machine_data(data.path(), "shop").join("tailscale/fake-logout-delay-ms");
    std::fs::write(&delay, "3000").unwrap();
    let commit = |tag: &str| {
        let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!([tag]));
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    };
    commit("tag:first");
    wait_until("the logout", RESTART_TIMEOUT, || {
        (!events("logout").is_empty()).then_some(())
    });
    commit("tag:second");
    std::fs::remove_file(&delay).unwrap();
    // Well within the minute a node gets to show the tags it waits for.
    wait_tagged(&daemon, "shop", json!(["tag:second"]));
    let tags: Vec<Value> = (events("login-interactive").iter())
        .map(|login| login["tags"].clone())
        .collect();
    assert_eq!(
        tags[1..],
        [json!(["tag:first"]), json!(["tag:second"])],
        "{tags:?}"
    );
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
}

#[test]
fn a_stopped_machine_with_other_tags_never_joins_beside_its_old_device() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = |tag: &str| {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.tailscale.as_mut().unwrap()["appTags"] = json!([tag]);
        config
    };
    let take_down = || {
        use base64::Engine as _;
        let path = machine_data(data.path(), "shop").join("tailscale/tailscaled.state");
        let mut state = machine_state(data.path(), "shop");
        let profile = state["_current-profile"].clone();
        let mut prefs: Value = serde_json::from_str(&state[&profile]).unwrap();
        prefs["Config"]["Node"]["stopped"] = json!(true);
        state.insert(profile, prefs.to_string());
        for value in state.values_mut() {
            *value = base64::engine::general_purpose::STANDARD.encode(&*value);
        }
        std::fs::write(&path, json!(state).to_string()).unwrap();
    };
    let events = |name: &str| machine_events_named(&fake, data.path(), "shop", name).len();
    let mut daemon = harness.daemon_with(&bucket, config("tag:before"));
    running(&daemon, None);
    serve_shop(&daemon);

    // With the same tags it comes up again as it was.
    daemon.stop();
    take_down();
    let mut daemon = harness.daemon_with(&bucket, config("tag:before"));
    running(&daemon, None);
    wait_tagged(&daemon, "shop", json!(["tag:before"]));
    assert_eq!((events("logout"), events("login-interactive")), (0, 1));

    // With others it needs a login, as its old device still: organismd gives
    // it a minute to come up, then logs it out first.
    daemon.stop();
    take_down();
    let daemon = harness.daemon_with(&bucket, config("tag:after"));
    running(&daemon, None);
    wait_until("the logout", Duration::from_secs(90), || {
        (events("logout") == 1).then_some(())
    });
    wait_tagged(&daemon, "shop", json!(["tag:after"]));
    assert_eq!(events("login-interactive"), 2);
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
}

#[test]
fn a_tag_change_whose_logout_fails_never_joins_beside_the_old_device() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    let events = |name: &str| machine_events_named(&fake, data.path(), "shop", name);
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    let (status, body) = commit_tags(&daemon, "shop", &[("shop", None)], json!(["tag:late"]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    // Only a tailscaled started again can log out again.
    let retried = |count: usize| {
        wait_until("another tailscaled to log out", 2 * RESTART_TIMEOUT, || {
            let pids: std::collections::BTreeSet<_> = (events("logout").iter())
                .map(|logout| logout["pid"].as_u64().unwrap())
                .collect();
            (pids.len() >= count).then_some(())
        });
    };
    retried(2);
    let machine = wait_machine(&daemon, "shop", "error");
    let error = machine["error"].as_str().unwrap();
    assert!(error.contains("log its old device out"), "{error}");

    // So it is after a restart of organismd.
    daemon.stop();
    let before = events("logout").len();
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_until("another logout", 2 * RESTART_TIMEOUT, || {
        (events("logout").len() > before).then_some(())
    });
    assert_eq!(events("login-interactive").len(), 1);
    assert_eq!(fake.devices(), ["organism-test", "shop"]);

    std::fs::remove_file(&outage).unwrap();
    wait_tagged(&daemon, "shop", json!(["tag:late"]));
    assert_eq!(events("login-interactive").len(), 2);
    assert_eq!(fake.devices(), ["organism-test", "shop"]);
}

#[test]
fn a_failed_logout_keeps_the_app_deleting_until_a_retry_succeeds() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    let state_dir = machine_data(data.path(), "shop").join("tailscale");
    let outage = state_dir.join("fake-logout-outage");
    std::fs::write(&outage, "").unwrap();
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    assert!(body.to_string().contains("fake logout outage"), "{body}");
    let logouts = || machine_events_named(&fake, data.path(), "shop", "logout").len();
    let deleting = |daemon: &Daemon| {
        wait_cleanup_error(daemon, "fake logout outage");
        let app = app_view(daemon, "shop");
        assert_eq!(app["deleting"], true, "{app}");
        let create = Some(json!({ "name": "shop" }));
        let (status, body) = daemon.request("POST", "/apps", create);
        assert_eq!(status, 409, "{body}");
        assert!(state_dir.join("tailscaled.state").exists());
    };
    deleting(&daemon);
    wait_until("a retry", RESTART_TIMEOUT, || {
        (logouts() >= 2).then_some(())
    });

    // The tombstone alone brings the machine back, only to log it out.
    daemon.stop();
    let (tried, started) = (logouts(), api.keys().len());
    let daemon = harness.daemon_with(&bucket, config());
    deleting(&daemon);
    assert!(logouts() > tried);
    std::fs::remove_file(&outage).unwrap();
    wait_gone(&daemon, "shop");
    assert!(!state_dir.exists());
    assert_eq!(api.keys().len(), started, "it never joined again");
    running(&daemon, None);
    serve_shop(&daemon);
}

#[test]
fn a_delete_that_fails_before_its_machine_leaves_keeps_its_port_taken() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // shop's Port block and address block, and no more.
    let first = harness::free_blocks(2);
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.port_range = Some((first, first + 7));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "side"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "shop", "serving");
    wait_until("side's Service", RESTART_TIMEOUT, || {
        (api.defines().iter())
            .any(|(define, _)| define["name"] == "svc:side")
            .then_some(())
    });
    let state_dir = machine_data(data.path(), "shop").join("tailscale");
    let before = machine_events(&fake, data.path(), "shop").len();

    // Its cleanup fails at side's Service, and its retries do.
    api.fail_deletes(1000);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    wait_until("two retries", 2 * RESTART_TIMEOUT, || {
        (app_view(&daemon, "shop")["nextCleanupRetry"].as_u64()).filter(|_| {
            daemon
                .logs()
                .matches("could not finish deleting App shop")
                .count()
                >= 2
        })
    });
    let events = machine_events(&fake, data.path(), "shop").split_off(before);
    assert!(events.is_empty(), "{events:?}");
    // The stopped Instance's Port block is free, the machine's isn't.
    // Another test may be trying the unbound ports, so a create may need more
    // than one go.
    let create = |name: &str| daemon.request("POST", "/apps", Some(json!({ "name": name })));
    let created = |name: &str| {
        wait_until("a free block", 2 * RESTART_TIMEOUT, || {
            (create(name).0 == 201).then_some(())
        });
    };
    created("blog");
    let (status, body) = create("news");
    assert_eq!(status, 409, "{body}");

    // Nor is it logged out before its serve config is emptied.
    let outage = state_dir.join("fake-serve-config-outage");
    std::fs::write(&outage, "").unwrap();
    api.fail_deletes(0);
    wait_cleanup_error(&daemon, "empty its serve config");
    let logouts = || machine_events_named(&fake, data.path(), "shop", "logout");
    assert!(logouts().is_empty());
    assert!(state_dir.join("tailscaled.state").exists());
    std::fs::remove_file(&outage).unwrap();
    wait_gone(&daemon, "shop");
    assert_eq!(logouts().len(), 1);
    created("news");
}

#[test]
fn a_deleting_apps_machine_that_has_yet_to_join_keeps_its_port_taken() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // shop's Port block and address block, and no more.
    let first = harness::free_blocks(2);
    let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    config.port_range = Some((first, first + 7));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    api.fail_keys(1000);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "side"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_machine(&daemon, "shop", "error");
    wait_until("side's Service", RESTART_TIMEOUT, || {
        (api.defines().iter())
            .any(|(define, _)| define["name"] == "svc:side")
            .then_some(())
    });
    api.fail_deletes(1000);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");

    // Once it joins it may still serve the port it was given.
    let create = |name: &str| daemon.request("POST", "/apps", Some(json!({ "name": name })));
    wait_until("the Port block to be free", 2 * RESTART_TIMEOUT, || {
        (create("blog").0 == 201).then_some(())
    });
    let (status, body) = create("news");
    assert_eq!(status, 409, "{body}");
    api.fail_keys(0);
    api.fail_deletes(0);
    wait_gone(&daemon, "shop");
    assert!(!machine_data(data.path(), "shop").exists());
}

#[test]
fn a_restart_during_a_delete_clears_what_the_machine_served_before_it_logs_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // shop's Port block and address block, and one more.
    let first = harness::free_blocks(3);
    let config = || {
        let mut config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
        config.port_range = Some((first, first + 11));
        config
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    let state_dir = machine_data(data.path(), "shop").join("tailscale");
    // The delete stops before it reaches the machine, as in a crash then.
    let outage = state_dir.join("fake-prefs-outage");
    std::fs::write(&outage, "").unwrap();
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    assert!(body.to_string().contains("raise its shields"), "{body}");
    daemon.stop();
    leave_serving(data.path(), "shop", first);
    let recorded = json!([first, first + 4, first + 8]).to_string();
    std::fs::write(state_dir.join("organismd-ports.json"), recorded).unwrap();
    let before = machine_events(&fake, data.path(), "shop").len();

    // A tailscaled whose shields don't go up is stopped, and its ports stay
    // taken though their App is a tombstone.
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_cleanup_error(&daemon, "raise its shields");
    let create = || daemon.request("POST", "/apps", Some(json!({ "name": "blog" })));
    let (status, body) = create();
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("no free port block"), "{body}");
    let spawned = machine_events(&fake, data.path(), "shop").split_off(before);
    let tailscaled = spawned[0]["pid"].as_u64().unwrap() as u32;
    wait_until("tailscaled to be stopped", RESTART_TIMEOUT, || {
        (!process_alive(tailscaled)).then_some(())
    });

    std::fs::remove_file(&outage).unwrap();
    wait_gone(&daemon, "shop");
    let mut events = machine_events(&fake, data.path(), "shop").split_off(before);
    events.retain(|event| event["event"] != "spawn");
    let steps: Vec<_> = (events.iter())
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    assert_eq!(steps, ["shields", "serve-config", "serve-config", "logout"]);
    assert_eq!(events[0]["up"], true);
    assert_eq!(
        (&events[2]["config"], &events[2]["closed"]),
        (&json!({}), &json!(true))
    );
    assert!(!state_dir.exists());
    let (status, body) = create();
    assert_eq!(status, 201, "{body}");
}

#[test]
fn an_app_created_again_never_starts_on_the_earlier_apps_machine() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    serve_shop(&daemon);
    let state_dir = machine_data(data.path(), "shop").join("tailscale");
    let files = [
        "tailscaled.state",
        "organismd-app.json",
        "organismd-ports.json",
    ];
    let left = files.map(|file| (file, std::fs::read(state_dir.join(file)).unwrap()));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());

    // As when another host finished the delete.
    std::fs::create_dir_all(&state_dir).unwrap();
    for (file, contents) in &left {
        std::fs::write(state_dir.join(file), contents).unwrap();
    }
    // While that can't be removed no machine starts, and it is tried again.
    chmod(&state_dir, 0o500);
    daemon.create_app("shop");
    let (status, body) = commit_scripts(&daemon, "shop", &["shop"]);
    assert_eq!(status, 200, "{body}");
    wait_machine_error(&daemon, "shop", "remove ");
    chmod(&state_dir, 0o700);
    wait_machine(&daemon, "shop", "serving");
    let starts = machine_events_named(&fake, data.path(), "shop", "start");
    assert_eq!(starts.len(), 2, "{starts:?}");
    for (file, contents) in &left[..2] {
        assert_ne!(&std::fs::read(state_dir.join(file)).unwrap(), contents);
    }
}

#[test]
fn a_machine_whose_shields_stay_down_at_start_is_stopped() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || app_machines(tailnet(&fake, &api, runtime.path(), data.path()));
    let mut daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    serve_shop(&daemon);
    daemon.stop();
    leave_serving(data.path(), "shop", 1);
    let outage = machine_data(data.path(), "shop").join("tailscale/fake-prefs-outage");
    std::fs::write(&outage, "").unwrap();
    let before = machine_events(&fake, data.path(), "shop").len();
    let daemon = harness.daemon_with(&bucket, config());
    let machine = wait_machine(&daemon, "shop", "error");
    let error = machine["error"].as_str().unwrap();
    assert!(error.contains("stopped tailscaled"), "{error}");
    let spawned = machine_events(&fake, data.path(), "shop").split_off(before);
    assert!(!process_alive(spawned[0]["pid"].as_u64().unwrap() as u32));
    std::fs::remove_file(&outage).unwrap();
    wait_machine(&daemon, "shop", "serving");
}

#[test]
fn a_machine_outlives_crashes_restarts_and_the_setting() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let off = || tailnet(&fake, &api, runtime.path(), data.path());
    let mut daemon = harness.daemon_with(&bucket, app_machines(off()));
    let shared = pid(&running(&daemon, None));
    for app in ["shop", "blog"] {
        daemon.create_app(app);
        let (status, body) = commit_scripts(&daemon, app, &[app]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        wait_machine(&daemon, app, "serving");
    }
    let labels = ["blog", "shop"];
    let ports = wait_served_ports(data.path(), &labels, |_| true);
    let blog = machine_view(&daemon, "blog");
    let instance = instance_pid(&daemon, "shop");

    // One App's tailscaled crashing leaves everything else alone.
    let killed = pid(&machine_view(&daemon, "shop"));
    signal(killed, libc::SIGKILL);
    wait_until("the machine to start again", RESTART_TIMEOUT, || {
        let machine = machine_view(&daemon, "shop");
        (machine["restarts"] == 1 && machine["state"] == "serving").then_some(())
    });
    assert_ne!(pid(&machine_view(&daemon, "shop")), killed);
    assert_eq!(machine_view(&daemon, "blog"), blog);
    assert_eq!(pid(&running(&daemon, None)), shared);
    assert_eq!(instance_pid(&daemon, "shop"), instance);
    assert_eq!(served_ports(data.path()), ports);

    // A restarted organismd brings each back as the same node, without a
    // key, though the setting is off by then: the record decides. What an
    // unclean stop left its machine serving goes before it serves again.
    daemon.stop();
    leave_serving(data.path(), "shop", 1);
    let writes = || machine_events_named(&fake, data.path(), "shop", "serve-config");
    let before = writes().len();
    let daemon = harness.daemon_with(&bucket, off());
    running(&daemon, None);
    for app in labels {
        assert_eq!(wait_machine(&daemon, app, "serving")["name"], app);
    }
    assert_eq!(wait_served_ports(data.path(), &labels, |_| true), ports);
    assert_eq!(writes()[before]["config"], json!({ "TCP": "65534 ports" }));
    assert_eq!(writes()[before + 1]["config"], json!({}));
    let (status, body) = commit_scripts(&daemon, "shop", &["shop", "cart"]);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let labels = ["blog", "cart", "shop"];
    let moved = wait_served_ports(data.path(), &labels, |moved| moved["shop"] != ports["shop"]);
    for script in ["shop", "cart"] {
        let answer = answer_on(moved[script], "other.test");
        assert_eq!(answer, (200, format!("{script} other.test")));
    }
    assert_eq!(recorded_machine(&bucket, "shop"), json!({ "name": "shop" }));
    assert_eq!(api.keys().len(), 3);
    for app in ["shop", "blog"] {
        let starts = machine_events_named(&fake, data.path(), app, "start");
        assert_eq!(starts.len(), 1, "{starts:?}");
    }

    // An App first Committed with the setting off gets a Service.
    deploy(&daemon, "news");
    wait_advertised(&fake, &["svc:cart", "svc:news"]);
    assert_eq!(recorded_machine(&bucket, "news"), Value::Null);
}

/// macOS has no parent-death signal.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_organismd_takes_its_tailscaleds_with_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let config = || DaemonConfig {
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let shared = pid(&running(&daemon, None));
    let machine = pid(&serve_shop(&daemon));
    let devices = fake.devices();
    daemon.kill();

    let gone = Instant::now() + RESTART_TIMEOUT;
    while [shared, machine].into_iter().any(process_alive) && Instant::now() < gone {
        thread::sleep(Duration::from_millis(50));
    }
    let mut left = vec![shared, machine];
    left.retain(|pid| process_alive(*pid));
    for pid in &left {
        signal(*pid, libc::SIGKILL);
    }
    assert!(left.is_empty(), "tailscaleds {left:?} survived");

    // The next one brings both back as the devices they were.
    thread::sleep(LEASE_TTL + Duration::from_secs(2));
    let daemon = harness.daemon_with(&bucket, config());
    running(&daemon, None);
    wait_machine(&daemon, "shop", "serving");
    wait_served_ports(data.path(), &["shop"], |_| true);
    assert_eq!(fake.devices(), devices);
    assert_eq!(api.keys().len(), 2);
}

#[test]
fn losing_the_lease_kills_every_machine() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
        },
    );
    let mut tailscaleds = vec![pid(&running(&daemon, None))];
    for app in ["shop", "blog"] {
        daemon.create_app(app);
        let (status, body) = commit_scripts(&daemon, app, &[app]);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        tailscaleds.push(pid(&wait_machine(&daemon, app, "serving")));
    }
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );
    assert!(!daemon.wait(LEASE_TTL).success());
    for tailscaled in tailscaleds {
        assert!(!process_alive(tailscaled), "{tailscaled} survived");
    }
    // Killed as they were, serving.
    let served = served_ports(data.path());
    assert!(served.keys().eq(["blog", "shop"]), "{served:?}");
}

#[test]
fn a_delete_and_a_clean_stop_drain_the_instance_before_its_machine() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..app_machines(tailnet(&fake, &api, runtime.path(), data.path()))
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    running(&daemon, None);
    let mut tailscaleds = Vec::new();
    for app in ["shop", "blog"] {
        daemon.create_app(app);
        commit_served(&daemon, app, gated_worker());
        tailscaleds.push(pid(&wait_machine(&daemon, app, "serving")));
    }
    let drained = |app: &str, (status, body, answered): (u16, String, f64)| {
        assert_eq!((status, body.as_str()), (200, "finished"));
        let writes = machine_events_named(&fake, data.path(), app, "serve-config");
        let last = writes.last().unwrap();
        assert_eq!(
            (&last["config"], &last["closed"]),
            (&json!({}), &json!(true))
        );
        assert!(answered < last["at"].as_f64().unwrap(), "{writes:?}");
    };

    proxy.hold_matching("_organism/apps/shop.json");
    let answer = thread::scope(|scope| {
        let delete = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until(
            "the delete's Registry write to be held",
            JOIN_TIMEOUT,
            || proxy.holding().then_some(()),
        );
        let request = request_in_flight(&daemon, "shop");
        proxy.forward_held();
        let (status, body) = delete.join().unwrap();
        assert_eq!(status, 204, "{body}\n{}", daemon.logs());
        request.join().unwrap()
    });
    drained("shop", answer);
    assert!(!process_alive(tailscaleds[0]));
    assert!(!machine_data(data.path(), "shop").exists());
    assert_eq!(recorded_machine(&bucket, "shop"), Value::Null);
    assert_eq!(wait_machine(&daemon, "blog", "serving")["restarts"], 0);

    let request = request_in_flight(&daemon, "blog");
    daemon.stop();
    drained("blog", request.join().unwrap());
    assert!(!process_alive(tailscaleds[1]));
}
