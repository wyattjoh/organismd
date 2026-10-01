//! Supervision: crashed Nodes come back with backoff, changes to a running
//! App roll out one Node at a time, and Apps share the host's budget.

mod harness;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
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

/// What Durable Object traffic saw while an App changed.
struct Traffic {
    served: usize,
    /// Writes celld answered with its fail-closed `DurabilityUnproven`: the
    /// cell's owner changed while the write's durability was being proven,
    /// so the client can't tell whether it landed.
    unproven: usize,
    failures: Vec<String>,
}

/// Sends requests through Ingress to several Durable Objects in turn until
/// stopped. A count that doesn't follow the last one is a failure, except
/// that after an unproven write the next may skip it.
fn durable_traffic(
    daemon: Arc<Daemon>,
    host: &'static str,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<Traffic> {
    thread::spawn(move || {
        let mut counts = [0u64; 8];
        let mut ambiguous = [false; 8];
        let mut traffic = Traffic {
            served: 0,
            unproven: 0,
            failures: Vec::new(),
        };
        for turn in 0.. {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let object = turn % counts.len();
            let (status, body) = daemon.ingress(host, &format!("/?name=counter-{object}"));
            let expected = counts[object] + 1;
            match body.trim().parse::<u64>() {
                Ok(count)
                    if status == 200
                        && (count == expected || ambiguous[object] && count == expected + 1) =>
                {
                    counts[object] = count;
                    ambiguous[object] = false;
                    traffic.served += 1;
                }
                _ if status == 500 && body.contains("DurabilityUnproven") => {
                    ambiguous[object] = true;
                    traffic.unproven += 1;
                }
                _ => traffic.failures.push(format!(
                    "counter-{object} after {}: {status} {body}",
                    counts[object]
                )),
            }
        }
        traffic
    })
}

fn replacements(daemon: &Daemon) -> usize {
    daemon
        .logs()
        .lines()
        .filter(|line| line.contains("organism: replacing Node"))
        .count()
}

#[test]
fn an_app_scales_and_rolls_under_durable_object_traffic_without_a_failed_request() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = Arc::new(harness.daemon(&bucket));
    let app = create(
        &daemon,
        json!({ "name": "steady", "hosts": ["steady.test"] }),
    );
    deploy(&daemon, "steady", counter());
    let first = pids(&app)[0];

    let stop = Arc::new(AtomicBool::new(false));
    let traffic = durable_traffic(daemon.clone(), "steady.test", stop.clone());
    let check = |what: &str| {
        thread::sleep(Duration::from_millis(500));
        assert!(!traffic.is_finished(), "traffic stopped during {what}");
    };

    // Scaling up starts the new Node first; the first then rolls to its
    // smaller share, handing its Durable Objects off.
    let grown = update(&daemon, "steady", json!({ "nodes": 2 }));
    check("scaling up");
    let grown_pids = pids(&grown);
    assert_eq!(grown_pids.len(), 2, "{grown}");
    assert_ne!(grown_pids[0], first);
    assert_eq!(
        grown["nodes"][0]["memoryMb"],
        Harness::memory_budget_mb() / 2,
        "{grown}"
    );
    assert_eq!(replacements(&daemon), 1);

    // A rolling change replaces both, one at a time.
    let rolled = update(&daemon, "steady", json!({ "env": { "ROLLED": "yes" } }));
    check("the rolling change");
    let rolled_pids = pids(&rolled);
    for (old, new) in grown_pids.iter().zip(&rolled_pids) {
        assert_ne!(old, new, "every Node is replaced");
        assert_eq!(process_env(*new, "ROLLED").as_deref(), Some("yes"));
    }
    assert_eq!(replacements(&daemon), 3);

    // Scaling down drains Node 1, handing its Durable Objects to Node 0,
    // which keeps running on its old, smaller share.
    let shrunk = update(&daemon, "steady", json!({ "nodes": 1 }));
    check("scaling down");
    assert_eq!(pids(&shrunk), rolled_pids[..1]);
    assert_eq!(replacements(&daemon), 3);

    stop.store(true, Ordering::SeqCst);
    let traffic = traffic.join().unwrap();
    assert!(
        traffic.failures.is_empty(),
        "{:#?}\n{}",
        traffic.failures,
        daemon.logs()
    );
    assert!(
        traffic.served > 20,
        "only {} requests went through",
        traffic.served
    );
    // At most one write caught mid-proof by each of the four handoffs.
    assert!(
        traffic.unproven <= 4,
        "{} unproven writes",
        traffic.unproven
    );
    let logs = daemon.logs();
    assert!(
        logs.contains("[steady] organism: draining Node 1"),
        "{logs}"
    );
}

#[test]
fn apps_split_the_host_budget() {
    // Fix the smaller boundary so four pinned Nodes exceed the host budget,
    // even when CI gives other tests room for its shared cgroup working set.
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

    // Raising the App's own limits rolls them out, though the share grows.
    let raised = update(&first, "grow", json!({ "memoryMb": 512 }));
    let raised_pids = pids(&raised);
    for (old, new) in pids(&shrunk).iter().zip(&raised_pids) {
        assert_ne!(old, new, "a raised memory limit replaces every Node");
        assert_eq!(
            process_env(*new, "CELLD_MAX_RSS_MB").as_deref(),
            Some("512")
        );
    }
    let weighted = update(&first, "grow", json!({ "placementWeight": 2 }));
    for (old, new) in raised_pids.iter().zip(&pids(&weighted)) {
        assert_ne!(old, new, "a raised placement weight replaces every Node");
        assert_eq!(
            process_env(*new, "CELLD_PLACEMENT_WEIGHT").as_deref(),
            Some("2")
        );
    }

    let changed = update(&first, "grow", json!({ "env": { "STAGE": "two" } }));
    first.stop();

    let second = harness.daemon(&bucket);
    let restored = get(&second, "grow");
    assert_eq!(restored["hosts"], json!(["grown.test"]), "{restored}");
    assert_eq!(restored["memoryMb"], 512, "{restored}");
    assert_eq!(restored["placementWeight"], 2, "{restored}");
    assert_eq!(restored["env"], json!({ "STAGE": "two" }), "{restored}");
    let nodes = restored["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "{restored}");
    for node in nodes {
        let pid = node["pid"].as_u64().unwrap();
        assert_eq!(process_env(pid, "STAGE").as_deref(), Some("two"));
        assert_eq!(process_env(pid, "CELLD_MAX_RSS_MB").as_deref(), Some("512"));
    }
    assert_ne!(pids(&changed), pids(&restored));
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
