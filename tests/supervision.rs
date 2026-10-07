//! Supervision: crashed Nodes come back with backoff, changes to a running
//! App replace its Node, and Apps share the host's budget.

mod harness;

use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, wait_until};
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

/// A Worker that counts requests in one Durable Object per `name`, so a
/// counter that skips or restarts shows a Durable Object lost or reset.
fn counter() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export class Counter {
  constructor(state) { this.state = state; }
  async fetch() {
    const n = ((await this.state.storage.get("n")) ?? 0) + 1;
    await this.state.storage.put("n", n);
    return new Response(String(n));
  }
}
export default {
  fetch(request, env) {
    const name = new URL(request.url).searchParams.get("name");
    return env.COUNTER.get(env.COUNTER.idFromName(name)).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "COUNTER", "class_name": "Counter" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Counter"] }],
        },
    })
}

fn deploy(daemon: &Daemon, name: &str, artifact: Value) {
    let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
    assert_eq!(status, 201, "stage: {body}");
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{name}/commit"),
        Some(json!({ "artifact": body["id"] })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

fn replacements(daemon: &Daemon) -> usize {
    daemon
        .logs()
        .lines()
        .filter(|line| line.contains("organism: replacing Node"))
        .count()
}

#[test]
fn a_rolled_node_resumes_its_durable_objects() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = create(
        &daemon,
        json!({ "name": "steady", "hosts": ["steady.test"] }),
    );
    deploy(&daemon, "steady", counter());
    let first = pids(&app)[0];
    let count = || {
        let (status, body) = daemon.ingress("steady.test", "/?name=counter-0");
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        body.trim().parse::<u64>().unwrap()
    };
    for expected in 1..=3 {
        assert_eq!(count(), expected);
    }

    // A changed config replaces the Node, which keeps its cells and resumes
    // them as itself.
    let rolled = update(&daemon, "steady", json!({ "env": { "ROLLED": "yes" } }));
    let rolled_pids = pids(&rolled);
    assert_eq!(rolled_pids.len(), 1, "{rolled}");
    assert_ne!(rolled_pids[0], first, "the Node is replaced");
    assert_eq!(
        process_env(rolled_pids[0], "ROLLED").as_deref(),
        Some("yes")
    );
    assert_eq!(replacements(&daemon), 1);
    assert_eq!(count(), 4);
    let logs = daemon.logs();
    assert!(
        logs.contains("[steady/0] organism: celld accepted Preserve shutdown"),
        "{logs}"
    );
}

#[test]
fn a_replacement_that_fails_to_start_is_retried_with_backoff() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = create(
        &daemon,
        json!({ "name": "stubborn", "hosts": ["stubborn.test"] }),
    );
    let first = pids(&app)[0];

    // A file where the Node's watch directory goes makes every start fail.
    let watch = daemon.data_dir.join("apps/stubborn/nodes/0/watch");
    std::fs::remove_dir_all(&watch).unwrap();
    std::fs::write(&watch, "not a directory").unwrap();
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/stubborn",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(!harness::process_alive(first as u32));

    // The App keeps its one Node, reported as failed and waiting to restart.
    wait_until("the failure in status", NODE_TIMEOUT, || {
        let app = get(&daemon, "stubborn");
        let nodes = app["nodes"].as_array().unwrap().clone();
        (nodes.len() == 1
            && nodes[0]["running"] == false
            && nodes[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("watch")))
        .then_some(())
    });

    // Once the cause is gone, the backoff brings a Node back with the change.
    std::fs::remove_file(&watch).unwrap();
    let pid = wait_until("the Node to restart", Duration::from_secs(90), || {
        let node = get(&daemon, "stubborn")["nodes"][0].clone();
        (node["running"] == true).then(|| node["pid"].as_u64().unwrap())
    });
    assert_eq!(process_env(pid, "ROLLED").as_deref(), Some("yes"));
}

#[test]
fn apps_split_the_host_budget() {
    // Fix the smaller boundary so the explicit limits below exceed the host
    // budget, even when CI gives other tests room for its shared cgroup
    // working set.
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            budget_memory_mb: Some(2048),
            ..DaemonConfig::default()
        },
    );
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

    // A second one halves it. Creating it never interrupts the first, whose
    // Node takes its new share when it next starts.
    let other = create(&daemon, json!({ "name": "other", "hosts": ["other.test"] }));
    assert_eq!(other["nodes"][0]["memoryMb"], 768, "{other}");
    assert_eq!(other["nodes"][0]["placementWeight"], 31, "{other}");
    let node = get(&daemon, "shared")["nodes"][0].clone();
    assert_eq!(node["pid"], shared["nodes"][0]["pid"]);
    assert_eq!(node["memoryMb"], 1536, "{node}");
    let changed = update(&daemon, "shared", json!({ "env": { "TUNED": "1" } }));
    let pid = changed["nodes"][0]["pid"].as_u64().unwrap();
    assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("768"));
    assert_eq!(
        process_env(pid, "CELLD_PLACEMENT_WEIGHT").as_deref(),
        Some("31")
    );

    // Explicit limits past the budget are refused, on create and on update.
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "greedy", "hosts": ["greedy.test"], "memoryMb": 1600 })),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("budget"), "{body}");
    let (status, body) = daemon.request("PATCH", "/apps/pinned", Some(json!({ "memoryMb": 2049 })));
    assert_eq!(status, 409, "{body}");
    assert_eq!(get(&daemon, "pinned")["memoryMb"], 512);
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
fn a_changed_limit_rolls_the_node_and_an_update_survives_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    let app = create(
        &first,
        json!({ "name": "grow", "hosts": ["grow.test"], "memoryMb": 256, "placementWeight": 1 }),
    );
    let original = pids(&app)[0];

    // A Host change leaves the Node alone.
    let moved = update(&first, "grow", json!({ "hosts": ["grown.test"] }));
    assert_eq!(pids(&moved), [original], "{moved}");
    assert_eq!(moved["hosts"], json!(["grown.test"]));

    // Raising the App's own limits rolls them out, though the share grows.
    let raised = update(&first, "grow", json!({ "memoryMb": 512 }));
    let raised_pid = pids(&raised)[0];
    assert_ne!(
        raised_pid, original,
        "a raised memory limit replaces the Node"
    );
    assert_eq!(
        process_env(raised_pid, "CELLD_MAX_RSS_MB").as_deref(),
        Some("512")
    );
    let weighted = update(&first, "grow", json!({ "placementWeight": 2 }));
    let weighted_pid = pids(&weighted)[0];
    assert_ne!(
        weighted_pid, raised_pid,
        "a raised placement weight replaces the Node"
    );
    assert_eq!(
        process_env(weighted_pid, "CELLD_PLACEMENT_WEIGHT").as_deref(),
        Some("2")
    );

    let changed = update(&first, "grow", json!({ "env": { "STAGE": "two" } }));
    first.stop();

    let second = harness.daemon(&bucket);
    let restored = get(&second, "grow");
    assert_eq!(restored["hosts"], json!(["grown.test"]), "{restored}");
    assert_eq!(restored["memoryMb"], 512, "{restored}");
    assert_eq!(restored["placementWeight"], 2, "{restored}");
    assert_eq!(restored["env"], json!({ "STAGE": "two" }), "{restored}");
    let restored_pids = pids(&restored);
    assert_eq!(restored_pids.len(), 1, "{restored}");
    let pid = restored_pids[0];
    assert_eq!(process_env(pid, "STAGE").as_deref(), Some("two"));
    assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("512"));
    assert_ne!(pids(&changed), restored_pids);
}

#[test]
fn a_node_inherits_none_of_the_daemons_own_environment() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = age::x25519::Identity::generate();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some("a-test-token-that-is-long-enough".to_string()),
            secrets_identity: Some(identity.to_string().expose_secret().to_string()),
            env: vec![(
                "ORGANISM_TEST_CANARY".to_string(),
                "daemon-only".to_string(),
            )],
            ..DaemonConfig::default()
        },
    );
    let app = create(
        &daemon,
        json!({ "name": "clean", "hosts": ["clean.test"], "env": { "GREETING": "hello" } }),
    );
    let pid = pids(&app)[0];

    for key in [
        "ORGANISM_TEST_CANARY",
        "ORGANISM_API_TOKEN",
        "ORGANISM_SECRETS_IDENTITY",
    ] {
        assert_eq!(process_env(pid, key), None, "{key} reached the Node");
    }
    // What the Node does get: the App's own env, the bucket credentials,
    // and organism's own settings.
    assert_eq!(process_env(pid, "GREETING").as_deref(), Some("hello"));
    assert_eq!(
        process_env(pid, "AWS_ACCESS_KEY_ID").as_deref(),
        Some(harness.minio.access_key.as_str())
    );
    assert!(process_env(pid, "CELLD_SHUTDOWN_TOTAL_MS").is_some());
    assert!(process_env(pid, "PATH").is_some());
}
