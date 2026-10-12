//! Committing an App with a Co-hosted Worker never lets the Fleet's selector,
//! which names that Worker between the Commit's first and last deploy, reach
//! a Node: no Node polls it, no Node starts meanwhile, and a Commit cut short
//! is rolled back to the App's last good one before any may.

mod harness;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use harness::{
    Daemon, DaemonConfig, Harness, child_pids, process_alive, process_environ, signal,
    try_http_get, wait_until,
};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(60);
/// What the Primary Worker's own deploy writes first that a Co-hosted
/// Worker's never does: its named pointer, `deploy/shop/current.json`, which
/// celld writes before it moves the selector back.
const PRIMARY_POINTER: &str = "deploy/shop/current.json";
const SELECTOR: &str = "shop/deploy/current.json";
const LEASE_TTL: Duration = Duration::from_secs(6);
const SKEW_MARGIN: Duration = Duration::from_secs(1);

/// The App's Primary Worker: `primary <version>` at `/`, and its Co-hosted
/// Worker's answer at `/greeter`.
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

/// The Co-hosted Worker, answering every request with `cohosted <version>`.
fn cohosted(version: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch(request, env) { return new Response(`cohosted ${env.VERSION}`); } };",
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
    let greeter = daemon.stage(cohosted(version));
    let api = daemon.stage(primary(version));
    json!([
        { "artifact": greeter, "script": "greeter" },
        { "artifact": api, "script": "shop" },
    ])
}

/// Sends the Commit of `artifacts` over the daemon's socket, so a test can
/// send it from another thread. The Primary Worker deploys under the App's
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

fn node_pid(daemon: &Daemon) -> u32 {
    wait_until("the App's Node", NODE_TIMEOUT, || {
        let app = app(daemon);
        (app["nodes"][0]["running"] == true)
            .then(|| app["nodes"][0]["pid"].as_u64().unwrap() as u32)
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
    let deadline = Instant::now() + NODE_TIMEOUT;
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

/// Requests `/` on the App's port without pause until dropped, recording
/// every answer that didn't come from the Primary Worker.
struct Load {
    stop: Arc<AtomicBool>,
    served: Arc<AtomicUsize>,
    wrong: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Load {
    fn start(port: Arc<Mutex<u64>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicUsize::new(0));
        let wrong = Arc::new(Mutex::new(Vec::new()));
        let thread = thread::spawn({
            let (stop, served, wrong) = (stop.clone(), served.clone(), wrong.clone());
            move || {
                while !stop.load(Ordering::SeqCst) {
                    let address = format!("127.0.0.1:{}", port.lock().unwrap());
                    // A Node that is down or starting refuses or fails a
                    // request; only a Worker's answer counts.
                    let Ok(response) =
                        try_http_get(&address, "shop", "/", Some(Duration::from_secs(5)))
                    else {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    };
                    if response.status != 200 {
                        continue;
                    }
                    match response.body.starts_with("primary ") {
                        true => served.fetch_add(1, Ordering::SeqCst),
                        false => {
                            wrong.lock().unwrap().push(response.body);
                            0
                        }
                    };
                }
            }
        });
        Self {
            stop,
            served,
            wrong,
            thread: Some(thread),
        }
    }

    /// Stops the load and returns how many requests the Primary Worker
    /// answered, failing should any other Worker have answered one.
    fn finish(mut self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
        let wrong = self.wrong.lock().unwrap();
        assert!(wrong.is_empty(), "answered by another Worker: {wrong:?}");
        self.served.load(Ordering::SeqCst)
    }
}

#[test]
fn a_node_never_polls_the_selector() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    // celld's pointer watcher runs with it: every Commit's forced reload,
    // which goes through the watcher, is adopted by the same Node.
    let mut pid = None;
    for version in ["v1", "v2", "v3"] {
        let (status, body) = commit(&daemon, version);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        serves(&daemon, "/", &format!("primary {version}"));
        serves(&daemon, "/greeter", &format!("cohosted {version}"));
        let serving = node_pid(&daemon);
        assert_eq!(*pid.get_or_insert(serving), serving, "the Node restarted");
    }
    let environ = process_environ(pid.unwrap()).expect("read the Node's environment");
    assert!(
        environ.contains(&"CELLD_DEPLOY_POLL_S=3153600000".to_string()),
        "{environ:?}"
    );

    // An App can't turn polling back on.
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "polling", "env": { "CELLD_DEPLOY_POLL_S": "1" } })),
    );
    assert_eq!(status, 400, "{body}");
}

#[test]
fn no_request_reaches_a_cohosted_worker_across_commits_and_a_crash() {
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
    let created = daemon.create_app("shop");
    let port = Arc::new(Mutex::new(created["port"].as_u64().unwrap()));
    // From before the first Commit, whose Node waits for its first Deployment.
    let load = Load::start(port.clone());

    for version in ["v1", "v2", "v3"] {
        let (status, body) = commit(&daemon, version);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        serves(&daemon, "/", &format!("primary {version}"));
    }

    // A Node that crashes while the selector names the Co-hosted Worker
    // restarts only once the Primary Worker is deployed.
    let crashed = node_pid(&daemon);
    proxy.hold_matching(PRIMARY_POINTER);
    let artifacts = workers(&daemon, "v4");
    let socket = daemon.socket.clone();
    let committing = thread::spawn(move || commit_workers(&socket, &artifacts));
    wait_until("the Primary Worker's deploy", NODE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"greeter\""), "{selector}");
    signal(crashed, libc::SIGKILL);
    wait_until("the Node to exit", NODE_TIMEOUT, || {
        (!process_alive(crashed)).then_some(())
    });
    // Well past the crash backoff.
    thread::sleep(Duration::from_secs(4));
    let held = app(&daemon);
    assert_eq!(held["nodes"][0]["pid"], crashed, "{held}");
    assert_eq!(held["nodes"][0]["running"], false, "{held}");
    assert!(
        daemon
            .logs()
            .contains("restart held until the App's Commit finishes"),
        "{}",
        daemon.logs()
    );

    proxy.forward_held();
    let (status, body) = committing.join().unwrap();
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    *port.lock().unwrap() = app(&daemon)["port"].as_u64().unwrap();
    serves(&daemon, "/", "primary v4");
    serves(&daemon, "/greeter", "cohosted v4");
    assert_ne!(node_pid(&daemon), crashed);

    let (status, body) = commit(&daemon, "v5");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    serves(&daemon, "/", "primary v5");
    assert!(
        load.finish() > 0,
        "the load never reached the Primary Worker"
    );
}

#[test]
fn a_commit_failing_on_its_primary_worker_leaves_the_last_good_one_serving() {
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

    // The Primary Worker's deploy fails once; the rollback that follows
    // deploys the last good Commit again.
    proxy.refuse_first_matching(PRIMARY_POINTER);
    let (status, body) = commit(&daemon, "v2");
    assert_eq!(status, 500, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("of Worker shop to App shop"), "{error}");
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "cohosted v1");
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"shop\""), "{selector}");
    let rolled = app(&daemon);
    assert_eq!(rolled["version"], version, "{rolled}");
    assert!(rolled.get("rollbackError").is_none(), "{rolled}");

    // A restarted Node reads the restored pointers, both Workers' included.
    let pid = node_pid(&daemon);
    signal(pid, libc::SIGKILL);
    wait_until("the Node to restart", NODE_TIMEOUT, || {
        (node_pid(&daemon) != pid).then_some(())
    });
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "cohosted v1");
}

#[test]
fn a_legacy_record_rolls_back_to_its_primary_worker_under_the_app_name() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let (status, body) = commit(&daemon, "v1");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    daemon.stop();

    // A record from before per-Worker Commits: its last Commit named no
    // default script, and its Primary Worker, deployed under the App's
    // name, by its own script.
    let key = "_organism/apps/shop.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let deployed = &mut record["deployed"];
    deployed.as_object_mut().unwrap().remove("defaultScript");
    deployed["workers"][1]["script"] = json!("shop-api");
    bucket.put(key, &record.to_string());

    // A first per-Worker Commit failing on its last deploy rolls back to
    // that Commit, the Primary Worker under the App's name again.
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log("restored App shop", NODE_TIMEOUT);
    serves(&daemon, "/", "primary v1");
    proxy.refuse_first_matching(PRIMARY_POINTER);
    let (status, body) = commit(&daemon, "v2");
    assert_eq!(status, 500, "{body}");
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "cohosted v1");
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"shop\""), "{selector}");
    assert!(app(&daemon).get("rollbackError").is_none());
    // The record is still the legacy one, so it can be rolled back again.
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert!(
        record["deployed"].get("defaultScript").is_none(),
        "{record}"
    );

    // Its next Commit that lands makes it a per-Worker one.
    let (status, body) = commit(&daemon, "v3");
    assert_eq!(status, 200, "{body}");
    serves(&daemon, "/", "primary v3");
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert_eq!(record["deployed"]["defaultScript"], "shop", "{record}");
}

#[test]
fn a_failed_rollback_holds_node_starts_until_it_succeeds() {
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

    // Every write of the Primary Worker's pointer fails, the rollback's too.
    proxy.refuse_matching(Some(PRIMARY_POINTER));
    let (status, body) = commit(&daemon, "v2");
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("of Worker shop to App shop"),
        "{body}"
    );
    let failed = app(&daemon);
    assert!(failed["rollbackError"].is_string(), "{failed}");
    let (_, status) = daemon.request("GET", "/status", None);
    let shop = &status["apps"][0];
    assert_eq!(shop["converged"], false, "{status}");
    // The running Node still serves the last good Primary Worker.
    serves(&daemon, "/", "primary v1");

    // The App is unhealthy: its Node, once crashed, stays down.
    let pid = node_pid(&daemon);
    signal(pid, libc::SIGKILL);
    thread::sleep(Duration::from_secs(4));
    let held = app(&daemon);
    assert_eq!(held["nodes"][0]["pid"], pid, "{held}");
    assert_eq!(held["nodes"][0]["running"], false, "{held}");
    // Nor may a Roll start one.
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "CHANGED": "1" } })),
    );
    assert_eq!(status, 409, "{body}");

    proxy.refuse_matching(None);
    wait_until("the rollback to succeed", NODE_TIMEOUT, || {
        app(&daemon).get("rollbackError").is_none().then_some(())
    });
    serves(&daemon, "/", "primary v1");
    serves(&daemon, "/greeter", "cohosted v1");
}

#[test]
fn a_restored_app_rolls_back_a_commit_its_daemon_died_in() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let (status, body) = commit(&daemon, "v1");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    proxy.hold_matching(PRIMARY_POINTER);
    let artifacts = workers(&daemon, "v2");
    let socket = daemon.socket.clone();
    let committing = thread::spawn(move || commit_workers(&socket, &artifacts));
    wait_until("the Primary Worker's deploy", NODE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    // macOS has no parent-death signal, so the daemon's Node and its held
    // `celld deploy` die with it only when killed too.
    let children = child_pids(daemon.pid());
    daemon.kill();
    for child in children {
        signal(child, libc::SIGKILL);
    }
    let _ = committing.join();
    proxy.release_held();
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"greeter\""), "{selector}");

    thread::sleep(LEASE_TTL + SKEW_MARGIN);
    let restored = harness.daemon_with(&bucket, config());
    serves(&restored, "/", "primary v1");
    serves(&restored, "/greeter", "cohosted v1");
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"shop\""), "{selector}");
}

/// The App's router, answering with `router <version>: ` and the answer of
/// the Co-hosted Worker for the Host `greeter`, as its Worker Service, and
/// of the Primary Worker for any other.
fn router(version: &str) -> Value {
    json!({
        "module": {
            "name": "router.js",
            "content": r#"
export default {
  async fetch(request, env) {
    const host = request.headers.get("Host").split(".")[0].split(":")[0];
    const response = await (host === "greeter" ? env.GREETER : env.PRIMARY).fetch(request);
    return new Response(`router ${env.VERSION}: ${await response.text()}`);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "VERSION": version },
            "services": [
                { "binding": "PRIMARY", "service": "shop" },
                { "binding": "GREETER", "service": "greeter" },
            ],
        },
    })
}

/// Both Workers of `version` and its router, last.
fn routed(daemon: &Daemon, version: &str) -> Value {
    let mut artifacts = workers(daemon, version);
    let router = daemon.stage(router(version));
    (artifacts.as_array_mut().unwrap()).push(json!({ "artifact": router, "router": true }));
    artifacts
}

#[test]
fn a_commit_failing_on_its_router_rolls_back_and_a_routed_app_restores() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let (status, body) = commit_workers(&daemon.socket, &routed(&daemon, "v1"));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let version = body["version"].clone();
    serves(&daemon, "/", "router v1: primary v1");
    // The Registry keeps the router among the Workers a rollback deploys.
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    let workers = &record["deployed"]["workers"];
    assert_eq!(workers[2]["router"], true, "{record}");

    // The router's deploy fails once, after the Primary Worker's moved the
    // selector; the rollback deploys the last good Commit, router and all.
    proxy.refuse_first_matching("deploy/organism-router/current.json");
    let (status, body) = commit_workers(&daemon.socket, &routed(&daemon, "v2"));
    assert_eq!(status, 500, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("of Worker organism-router to App shop"),
        "{error}"
    );
    serves(&daemon, "/", "router v1: primary v1");
    serves(&daemon, "/greeter", "router v1: cohosted v1");
    serves_as(&daemon, "greeter", "/", "router v1: cohosted v1");
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"organism-router\""), "{selector}");
    let rolled = app(&daemon);
    assert_eq!(rolled["version"], version, "{rolled}");
    assert!(rolled.get("rollbackError").is_none(), "{rolled}");

    // A restored App whose selector names its router serves it, rolling
    // nothing back.
    let children = child_pids(daemon.pid());
    daemon.kill();
    for child in children {
        signal(child, libc::SIGKILL);
    }
    thread::sleep(LEASE_TTL + SKEW_MARGIN);
    let restored = harness.daemon_with(&bucket, config());
    serves(&restored, "/", "router v1: primary v1");
    assert!(
        !restored.logs().contains("rolled back"),
        "{}",
        restored.logs()
    );
}

/// Kills the daemon, its Nodes and its `celld deploy`s, whose deploy of
/// the App's router `proxy` holds, and lets the held write go.
fn kill_mid_commit(daemon: &mut Daemon, proxy: &harness::Proxy) {
    // macOS has no parent-death signal, so the daemon's Node and its held
    // `celld deploy` die with it only when killed too.
    let children = child_pids(daemon.pid());
    daemon.kill();
    for child in children {
        signal(child, libc::SIGKILL);
    }
    proxy.release_held();
}

const ROUTER_POINTER: &str = "deploy/organism-router/current.json";

/// Runs a routed Commit of `v2` to the App until its router's deploy, kills
/// the daemon there, and restores it, holding the rollback's write of
/// `rollback` until the App is seen to have no Node, then returns the
/// restored daemon.
fn restore_cut_short_before_the_router(
    harness: &Harness,
    bucket: &harness::TestBucket,
    proxy: &harness::Proxy,
    config: impl Fn() -> DaemonConfig,
    mut daemon: Daemon,
    rollback: &str,
) -> Daemon {
    proxy.hold_matching(ROUTER_POINTER);
    let artifacts = routed(&daemon, "v2");
    let socket = daemon.socket.clone();
    let committing = thread::spawn(move || commit_workers(&socket, &artifacts));
    wait_until("the router's deploy", NODE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    kill_mid_commit(&mut daemon, proxy);
    let _ = committing.join();
    // The Primary Worker's deploy moved the selector back to it.
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"shop\""), "{selector}");

    thread::sleep(LEASE_TTL + SKEW_MARGIN);
    proxy.hold_matching(rollback);
    let restored = harness.daemon_with(bucket, config());
    wait_until("the rollback's last deploy", NODE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    // Node starts are held until the rollback's last deploy.
    let held = app(&restored);
    let nodes = held["nodes"].as_array();
    assert!(
        nodes.is_none_or(|nodes| nodes.iter().all(|node| node["running"] != true)),
        "{held}"
    );
    proxy.release_held();
    restored
}

#[test]
fn a_restore_rolls_back_a_routed_commit_cut_short_before_its_router() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let (status, body) = commit_workers(&daemon.socket, &routed(&daemon, "v1"));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    let restored = restore_cut_short_before_the_router(
        &harness,
        &bucket,
        &proxy,
        config,
        daemon,
        ROUTER_POINTER,
    );
    serves(&restored, "/", "router v1: primary v1");
    serves_as(&restored, "greeter", "/", "router v1: cohosted v1");
    let selector = bucket.get(SELECTOR).expect("the selector");
    assert!(selector.contains("\"organism-router\""), "{selector}");
    assert!(
        restored
            .logs()
            .contains("rolled back to the last good Commit"),
        "{}",
        restored.logs()
    );
}

#[test]
fn a_restore_rolls_back_an_apps_first_routed_commit_cut_short_before_its_router() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let (status, body) = commit(&daemon, "v1");
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    // The selector is on the App's name, as after the unrouted Commit, but
    // the Registry says the Commit under way ends on its router.
    let restored = restore_cut_short_before_the_router(
        &harness,
        &bucket,
        &proxy,
        config,
        daemon,
        PRIMARY_POINTER,
    );
    serves(&restored, "/", "primary v1");
    serves(&restored, "/greeter", "cohosted v1");
    assert!(
        restored
            .logs()
            .contains("rolled back to the last good Commit"),
        "{}",
        restored.logs()
    );
    // The rollback records that the Commit under way ended.
    wait_until("the rollback's record", NODE_TIMEOUT, || {
        let record: Value = serde_json::from_str(&bucket.get("_organism/apps/shop.json")?).ok()?;
        record.get("committing").is_none().then_some(())
    });
}
