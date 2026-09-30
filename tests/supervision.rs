//! Supervision: crashed Nodes come back with backoff, changes to a running
//! App roll out one Node at a time, and Apps share the host's budget.

mod harness;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use harness::{Daemon, Harness, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

fn create(daemon: &Daemon, app: Value) -> Value {
    let (status, body) = daemon.request("POST", "/apps", Some(app.clone()));
    assert_eq!(status, 201, "create {app}: {body}\n{}", daemon.logs());
    body
}

fn update(daemon: &Daemon, name: &str, patch: Value) -> Value {
    let (status, body) = daemon.request("PATCH", &format!("/apps/{name}"), Some(patch.clone()));
    assert_eq!(
        status,
        200,
        "update {name} with {patch}: {body}\n{}",
        daemon.logs()
    );
    body
}

fn get(daemon: &Daemon, name: &str) -> Value {
    let (status, body) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "get {name}: {body}");
    body
}

fn pids(app: &Value) -> Vec<u64> {
    app["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["pid"].as_u64().unwrap())
        .collect()
}

/// The environment variable `key` of the running process `pid`.
fn process_env(pid: u64, key: &str) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    environ
        .split(|&byte| byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .find_map(|entry| entry.strip_prefix(&format!("{key}=")).map(str::to_string))
}

fn kill(pid: u64) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Kills the App's only Node and returns the replacement's pid and how long
/// it took to start.
fn crash(daemon: &Daemon, name: &str, restarts: u64) -> (u64, Duration) {
    let pid = pids(&get(daemon, name))[0];
    let killed = Instant::now();
    kill(pid);
    let replacement = wait_until("the Node to restart", NODE_TIMEOUT, || {
        let node = get(daemon, name)["nodes"][0].clone();
        (node["pid"].as_u64() != Some(pid) && node["running"] == true).then_some(node)
    });
    assert_eq!(replacement["restarts"], restarts, "{replacement}");
    (replacement["pid"].as_u64().unwrap(), killed.elapsed())
}

#[test]
fn a_killed_node_restarts_with_backoff() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create(
        &daemon,
        json!({ "name": "crashy", "hosts": ["crashy.test"], "env": { "RUST_LOG": "info" } }),
    );

    let (_, first) = crash(&daemon, "crashy", 1);
    assert!(first >= Duration::from_millis(900), "{first:?}");
    let (pid, second) = crash(&daemon, "crashy", 2);
    assert!(second >= Duration::from_millis(1900), "{second:?}");
    let logs = daemon.logs();
    assert!(
        logs.contains("[crashy/0] organism: restarting in 1s")
            && logs.contains("[crashy/0] organism: restarting in 2s"),
        "{logs}"
    );

    // The replacement keeps the App's environment and its OTEL name.
    assert_eq!(process_env(pid, "RUST_LOG").as_deref(), Some("info"));
    assert_eq!(
        process_env(pid, "OTEL_SERVICE_NAME").as_deref(),
        Some("crashy")
    );
    assert_eq!(process_env(pid, "CELLD_NODE").as_deref(), Some("crashy.0"));
}

/// A Worker that answers every request with a fixed body.
fn hello() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch() { return new Response('hello'); } };",
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

fn deploy(daemon: &Daemon, name: &str) {
    let (status, body) = daemon.request("POST", "/artifacts", Some(hello()));
    assert_eq!(status, 201, "stage: {body}");
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{name}/commit"),
        Some(json!({ "artifact": body["id"] })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

#[test]
fn a_rolling_env_change_fails_no_request() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = Arc::new(harness.daemon(&bucket));
    let app = create(
        &daemon,
        json!({ "name": "steady", "hosts": ["steady.test"], "nodes": 2 }),
    );
    deploy(&daemon, "steady");
    let before = pids(&app);

    let stop = Arc::new(AtomicBool::new(false));
    let traffic = thread::spawn({
        let (daemon, stop) = (daemon.clone(), stop.clone());
        move || {
            let mut failures = Vec::new();
            let mut served = 0;
            while !stop.load(Ordering::SeqCst) {
                match daemon.ingress("steady.test", "/") {
                    (200, _) => served += 1,
                    failure => failures.push(failure),
                }
            }
            (served, failures)
        }
    });

    let changed = update(&daemon, "steady", json!({ "env": { "ROLLED": "yes" } }));
    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::SeqCst);
    let (served, failures) = traffic.join().unwrap();
    assert!(failures.is_empty(), "{failures:?}\n{}", daemon.logs());
    assert!(served > 10, "only {served} requests went through");

    assert_eq!(changed["env"], json!({ "ROLLED": "yes" }));
    let after = pids(&changed);
    assert_eq!(after.len(), 2);
    for (old, new) in before.iter().zip(&after) {
        assert_ne!(old, new, "every Node is replaced");
        assert_eq!(process_env(*new, "ROLLED").as_deref(), Some("yes"));
    }
    let logs = daemon.logs();
    let replaced: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("organism: replacing Node"))
        .collect();
    assert_eq!(replaced.len(), 2, "{logs}");
}

#[test]
fn apps_split_the_host_budget() {
    // The harness's budget is 2048 MB and a placement weight of 64.
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let pinned = create(
        &daemon,
        json!({ "name": "pinned", "hosts": ["pinned.test"], "memoryMb": 512, "placementWeight": 1 }),
    );
    let node = &pinned["nodes"][0];
    assert_eq!(node["memoryMb"], 512, "{pinned}");
    assert_eq!(node["placementWeight"], 1, "{pinned}");
    let pid = node["pid"].as_u64().unwrap();
    assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("512"));
    assert_eq!(
        process_env(pid, "CELLD_PLACEMENT_WEIGHT").as_deref(),
        Some("1")
    );

    // Alone, an App without limits takes the rest.
    let shared = create(
        &daemon,
        json!({ "name": "shared", "hosts": ["shared.test"] }),
    );
    assert_eq!(shared["nodes"][0]["memoryMb"], 1536, "{shared}");
    assert_eq!(shared["nodes"][0]["placementWeight"], 63, "{shared}");

    // A second one halves it, and the first one's Node follows.
    let other = create(&daemon, json!({ "name": "other", "hosts": ["other.test"] }));
    assert_eq!(other["nodes"][0]["memoryMb"], 768, "{other}");
    assert_eq!(other["nodes"][0]["placementWeight"], 31, "{other}");
    let node = wait_until("shared's Node to take its new share", NODE_TIMEOUT, || {
        let node = get(&daemon, "shared")["nodes"][0].clone();
        (node["memoryMb"] == 768 && node["running"] == true).then_some(node)
    });
    let pid = node["pid"].as_u64().unwrap();
    assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("768"));

    // Explicit limits past the budget are refused, on create and on update.
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "greedy", "hosts": ["greedy.test"], "memoryMb": 1600 })),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("budget"), "{body}");
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/pinned",
        Some(json!({ "nodes": 4, "placementWeight": 1 })),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(get(&daemon, "pinned")["nodes"].as_array().unwrap().len(), 1);
    assert!(bucket.keys("_organism/apps").len() == 3);
}

#[test]
fn refuses_env_keys_organism_controls() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for key in [
        "CELLD_BUCKET",
        "CELLD_ADDR",
        "CELLD_WATCH",
        "CELLD_NODE",
        "CELLD_MAX_RSS_MB",
        "AWS_SECRET_ACCESS_KEY",
    ] {
        let (status, body) = daemon.request(
            "POST",
            "/apps",
            Some(json!({ "name": "tuned", "hosts": ["tuned.test"], "env": { key: "x" } })),
        );
        assert_eq!(status, 400, "{key}: {body}");
        assert!(body["error"].as_str().unwrap().contains(key), "{body}");
    }
    assert!(bucket.keys("_organism/apps").is_empty());

    create(&daemon, json!({ "name": "tuned", "hosts": ["tuned.test"] }));
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/tuned",
        Some(json!({ "env": { "CELLD_PLACEMENT_WEIGHT": "64" } })),
    );
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.request("PATCH", "/apps/tuned", Some(json!({ "name": "renamed" })));
    assert_eq!(status, 400, "{body}");
}

#[test]
fn scaling_only_adds_or_drains_nodes_and_an_update_survives_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    // With explicit limits, so a Node's share doesn't change with the count.
    let app = create(
        &first,
        json!({ "name": "grow", "hosts": ["grow.test"], "memoryMb": 256, "placementWeight": 1 }),
    );
    let original = pids(&app)[0];

    let grown = update(
        &first,
        "grow",
        json!({ "nodes": 3, "hosts": ["grown.test"] }),
    );
    let grown_pids = pids(&grown);
    assert_eq!(grown_pids.len(), 3, "{grown}");
    assert_eq!(grown_pids[0], original, "scaling up leaves Node 0 alone");
    assert_eq!(grown["hosts"], json!(["grown.test"]));

    let shrunk = update(&first, "grow", json!({ "nodes": 2 }));
    assert_eq!(pids(&shrunk), grown_pids[..2], "scaling down only drains");
    assert!(!harness::process_alive(grown_pids[2] as u32));

    let changed = update(&first, "grow", json!({ "env": { "STAGE": "two" } }));
    first.stop();

    let second = harness.daemon(&bucket);
    let restored = get(&second, "grow");
    assert_eq!(restored["hosts"], json!(["grown.test"]), "{restored}");
    assert_eq!(restored["memoryMb"], 256, "{restored}");
    assert_eq!(restored["env"], json!({ "STAGE": "two" }), "{restored}");
    let nodes = restored["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "{restored}");
    for node in nodes {
        let pid = node["pid"].as_u64().unwrap();
        assert_eq!(process_env(pid, "STAGE").as_deref(), Some("two"));
        assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("256"));
    }
    assert_ne!(pids(&changed), pids(&restored));
}
