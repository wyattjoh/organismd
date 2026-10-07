//! organismd joins a tailnet through a `tailscaled` it runs itself, here a
//! fake one serving a fake LocalAPI, with auth keys minted from a fake
//! Tailscale API. No test reaches a real tailnet.

mod harness;

use std::path::Path;
use std::time::Duration;

use harness::{
    CLIENT_SECRET, Daemon, DaemonConfig, FakeTailscaleApi, FakeTailscaled, Harness, TestBucket,
    process_alive, wait_until,
};
use serde_json::{Value, json};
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
    let state_dir = data.path().join("tailscale");
    assert!(
        args.contains(&format!("--statedir={}", state_dir.display()).as_str()),
        "{args:?}"
    );
    let socket = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--socket="))
        .unwrap();
    assert_eq!(Path::new(socket).parent(), Some(runtime.path()));
    assert!(
        Path::new(socket)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("organism-")
    );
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
    let calls: Vec<Value> = fake
        .events()
        .into_iter()
        .filter(|event| event["event"] != "spawn")
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0]["event"], "start");
    assert_eq!(calls[0]["authKey"], "tskey-auth-fake1-secret");
    assert_eq!(
        calls[0]["prefs"],
        json!({
            "WantRunning": true,
            "Hostname": "organism-test",
            "AdvertiseTags": ["tag:organism", "tag:extra"],
        })
    );
    assert_eq!(calls[1]["event"], "login-interactive");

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
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(first as libc::pid_t, libc::SIGKILL);
    }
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

    // A clean stop stops tailscaled after the Nodes drain.
    let second = pid(&tailscale);
    daemon.stop();
    assert!(!process_alive(second), "tailscaled {second} survived");
    let logs = daemon.logs();
    let nodes = logs.find("stopping every Node").expect("Nodes drained");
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
    let tailscale = running(&daemon, None);
    assert_eq!(tailscale["error"], Value::Null, "{tailscale}");
    assert_eq!(api.keys().len(), 1);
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

    let old = FakeTailscaled::new("1.92.0");
    let output = refusal(
        &harness,
        &bucket,
        tailnet(&old, &api, runtime.path(), data.path()),
    );
    assert!(
        output.contains("tailscaled on PATH is version 1.92.0"),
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
    assert!(fake.events().is_empty());
    assert!(api.keys().is_empty());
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
    // PATH holds celld and nothing else.
    let bin = TempDir::new().unwrap();
    std::os::unix::fs::symlink(harness::which("celld"), bin.path().join("celld")).unwrap();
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
}
