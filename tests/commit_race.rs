//! A Commit that fails or whose daemon dies mid-flight never replaces the
//! App's last acknowledged Commit: the old Version keeps serving, and a
//! restored daemon serves it again.

mod harness;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness, signal, try_http_get, wait_until};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(60);
const LEASE_TTL: Duration = Duration::from_secs(6);
/// organismd's clock-skew margin, a sixth of the TTL, which a daemon taking
/// over waits past the expiry it reads.
const SKEW_MARGIN: Duration = Duration::from_secs(1);

/// The App's primary Worker: `primary <version>` at `/`, and its other member's
/// answer at `/greeter`.
fn primary(version: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  fetch(request, env) {
    if (new URL(request.url).pathname === "/greeter") {
      return env.GREETER.fetch("http://greeter/");
    }
    return new Response(`primary ${env.VERSION}`);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "VERSION": version },
            "services": [{ "binding": "GREETER", "service": "greeter" }],
        },
    })
}

/// The App's other member, answering every request with `member <version>`.
fn member(version: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch(request, env) { return new Response(`member ${env.VERSION}`); } };",
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "VERSION": version },
        },
    })
}

/// Commits `version` of both Workers to `shop` and returns the answer.
fn commit(daemon: &Daemon, version: &str) -> (u16, Value) {
    let artifacts = workers(daemon, version);
    commit_workers(&daemon.socket, &artifacts)
}

fn workers(daemon: &Daemon, version: &str) -> Value {
    let greeter = daemon.stage(member(version));
    let api = daemon.stage(primary(version));
    json!([
        { "artifact": greeter, "script": "greeter" },
        { "artifact": api, "script": "shop" },
    ])
}

/// Sends the Commit of `artifacts` over the daemon's socket, so a test can
/// send it from another thread. The primary Worker deploys under the App's
/// name, `shop`, and serves the Hosts naming no Worker.
fn commit_workers(socket: &Path, artifacts: &Value) -> (u16, Value) {
    let body = json!({ "workers": artifacts, "defaultScript": "shop" }).to_string();
    let mut stream = UnixStream::connect(socket).unwrap();
    write!(
        stream,
        "POST /apps/shop/commit HTTP/1.1\r\nHost: organismd\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = (head.split(' ').nth(1)).and_then(|code| code.parse().ok());
    (
        status.unwrap_or(0),
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}

fn app(daemon: &Daemon) -> Value {
    daemon.request("GET", "/apps/shop", None).1
}

fn instance_pid(daemon: &Daemon) -> u32 {
    wait_until("the App's Instance", INSTANCE_TIMEOUT, || {
        let app = app(daemon);
        (app["instances"][0]["running"] == true)
            .then(|| app["instances"][0]["pid"].as_u64().unwrap() as u32)
    })
}

/// Waits until `GET path` on the App answers `body`.
fn serves(daemon: &Daemon, path: &str, body: &str) {
    serves_as(daemon, "shop", path, body);
}

/// Waits until `GET path` with `Host: host` on the App answers `body`, as
/// a Tailscale Service named `host`, which keeps the client's Host, would
/// reach it.
fn serves_as(daemon: &Daemon, host: &str, path: &str, body: &str) {
    let deadline = Instant::now() + INSTANCE_TIMEOUT;
    let mut last = None;
    while Instant::now() < deadline {
        let address = format!("127.0.0.1:{}", app(daemon)["port"]);
        match try_http_get(&address, host, path, Some(Duration::from_secs(5))) {
            Ok(response) if response.status == 200 && response.body == body => return,
            answer => last = Some(answer.map(|response| (response.status, response.body))),
        }
        thread::sleep(Duration::from_millis(250));
    }
    panic!(
        "the App never answered {host}{path} with {body:?}, last {last:?}\n{}\n{}",
        app(daemon),
        daemon.logs()
    );
}

#[test]
fn a_commit_whose_registry_write_is_refused_leaves_the_last_good_one_serving() {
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
    let (status, body) = commit(&daemon, "v1");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let version = body["version"].clone();

    // The Registry refuses v2's record, so v2 is never acknowledged.
    proxy.refuse_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    let (status, body) = commit(&daemon, "v2");
    assert!(status >= 400, "{status}: {body}");
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "member v1");
    let kept = app(&daemon);
    assert_eq!(kept["version"], version, "{kept}");

    // A restarted Instance serves the last good Commit's Workers again.
    let pid = instance_pid(&daemon);
    signal(pid, libc::SIGKILL);
    wait_until("the Instance to restart", INSTANCE_TIMEOUT, || {
        (instance_pid(&daemon) != pid).then_some(())
    });
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "member v1");
}

#[test]
fn a_restored_app_serves_the_commit_before_the_one_its_daemon_died_in() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let (status, body) = commit(&daemon, "v1");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let version = body["version"].clone();
    let old_pid = instance_pid(&daemon);

    // The daemon dies with v2's Registry write held, so it never lands.
    let artifacts = workers(&daemon, "v2");
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    let socket = daemon.socket.clone();
    thread::scope(|scope| {
        let committing = scope.spawn(|| commit_workers(&socket, &artifacts));
        wait_until("v2's Registry write", INSTANCE_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        daemon.kill();
        // Without a parent-death signal, as on macOS, end the Instance as it
        // would.
        #[cfg(not(target_os = "linux"))]
        signal(old_pid, libc::SIGKILL);
        let _ = committing.join();
    });
    drop(proxy);
    // The dead daemon's Commit never landed: the record still names v1.
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["version"], version, "{record}");

    // The crashed daemon's lease runs out before another may take over.
    thread::sleep(LEASE_TTL * 2 + SKEW_MARGIN);
    let restored = harness.daemon(&bucket);
    serves(&restored, "/", "primary v1");
    serves(&restored, "/greeter", "member v1");
    assert_ne!(instance_pid(&restored), old_pid);
}
