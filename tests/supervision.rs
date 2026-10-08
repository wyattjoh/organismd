//! Supervision: crashed Nodes come back with backoff, changes to a running
//! App Roll it onto a new Node, and Apps share the host's budget.

mod harness;

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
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
        json!({ "name": "crashy", "env": { "RUST_LOG": "info" } }),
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

fn rolls(daemon: &Daemon) -> usize {
    daemon
        .logs()
        .lines()
        .filter(|line| line.contains("organism: rolling to Node"))
        .count()
}

/// The status and body of `GET <path>` on the Node listening on `port`, or
/// `None` when nothing answers there.
fn node_get(port: u64, path: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port as u16)).ok()?;
    stream.set_read_timeout(Some(NODE_TIMEOUT)).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: node.test\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, body.to_string()))
}

/// The next value of the counter `counter-0` on the Node at `port`.
fn count(daemon: &Daemon, port: u64) -> u64 {
    match node_get(port, "/?name=counter-0") {
        Some((200, body)) => body.trim().parse().unwrap(),
        answer => panic!("{answer:?}\n{}", daemon.logs()),
    }
}

/// One free port in 30000-32700, outside MinIO's and the kernel's ranges.
fn free_port() -> u16 {
    let seed = u64::from(std::process::id())
        ^ u64::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
        );
    (0..2700)
        .map(|step| 30000 + ((seed + step) % 2700) as u16)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("a free port in 30000-32700")
}

#[test]
fn a_roll_hands_the_apps_durable_objects_to_a_node_of_the_next_generation() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = create(&daemon, json!({ "name": "steady" }));
    deploy(&daemon, "steady", counter());
    let first = pids(&app)[0];
    let old_port = app["port"].as_u64().unwrap();
    for expected in 1..=3 {
        assert_eq!(count(&daemon, old_port), expected);
    }

    // A changed config Rolls the App: the old Node keeps serving until a
    // Node of the next generation, on its own port, serves, then hands it
    // its cells. Requests meanwhile go to another counter, since a handoff
    // can catch an in-flight write (DurabilityUnproven) and blur its count.
    let done = std::sync::atomic::AtomicBool::new(false);
    let (rolled, answers) = std::thread::scope(|scope| {
        let requests = scope.spawn(|| {
            let mut answers = Vec::new();
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                answers.push(node_get(old_port, "/?name=counter-1"));
                std::thread::sleep(Duration::from_millis(50));
            }
            answers
        });
        let rolled = update(&daemon, "steady", json!({ "env": { "ROLLED": "yes" } }));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        (rolled, requests.join().unwrap())
    });
    // The old Node answered every request it took until it handed off;
    // after that its port no longer answers.
    let served: Vec<u64> = answers
        .iter()
        .map_while(|answer| match answer {
            Some((200, body)) => Some(body.trim().parse().unwrap()),
            _ => None,
        })
        .collect();
    assert!(!served.is_empty(), "{answers:?}\n{}", daemon.logs());
    assert!(
        answers[served.len()..]
            .iter()
            .all(|answer| !matches!(answer, Some((200, _)))),
        "{answers:?}"
    );
    assert_eq!(served, (1..=served.len() as u64).collect::<Vec<_>>());

    let rolled_pids = pids(&rolled);
    assert_eq!(rolled_pids.len(), 1, "{rolled}");
    assert_ne!(rolled_pids[0], first, "the Node is replaced");
    assert!(!harness::process_alive(first as u32));
    assert_eq!(
        process_env(rolled_pids[0], "ROLLED").as_deref(),
        Some("yes")
    );
    assert_eq!(
        process_env(rolled_pids[0], "CELLD_NODE").as_deref(),
        Some("steady.1")
    );
    let node = &rolled["nodes"][0];
    assert_eq!(node["generation"], 1, "{rolled}");
    let port = rolled["port"].as_u64().unwrap();
    assert_ne!(port, old_port, "{rolled}");
    assert_eq!(node["publicPort"], port, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
    assert_eq!(rolls(&daemon), 1);
    assert_eq!(count(&daemon, port), 4);
    let nodes = daemon.data_dir.join("apps/steady/nodes");
    assert!(!nodes.join("0").exists(), "the old Node's data is deleted");
    assert!(nodes.join("1").exists());
    let logs = daemon.logs();
    assert!(
        logs.contains("[steady/0] organism: celld accepted Handoff shutdown"),
        "{logs}"
    );
}

#[test]
fn a_roll_that_finds_no_port_keeps_the_old_node_and_config() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let port = free_port();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        port_range: Some((port, port)),
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let app = create(&daemon, json!({ "name": "stubborn" }));
    let first = pids(&app)[0];

    // The App's Node holds the range's only port, so the next generation
    // has none: the change isn't applied, the old Node keeps running its
    // config, and the failure shows in the answer and in status.
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/stubborn",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("Roll to Node 1 failed")
            && error.contains("not applied")
            && error.contains("celld.portRange"),
        "{error}"
    );
    let (_, status) = daemon.request("GET", "/status", None);
    let app = &status["apps"][0];
    assert_eq!(pids(app), [first], "{app}");
    assert_eq!(app["nodes"][0]["generation"], 0, "{app}");
    assert_eq!(app["port"], port, "{app}");
    assert_eq!(app["roll"]["state"], "failed", "{app}");
    assert_eq!(app["roll"]["generation"], 1, "{app}");
    assert!(
        app["roll"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("celld.portRange")),
        "{app}"
    );
    assert_eq!(app["env"], json!({}), "{app}");
    assert_eq!(process_env(first, "ROLLED"), None);
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/stubborn.json").unwrap()).unwrap();
    // An empty env isn't stored at all.
    assert_eq!(record["app"]["env"]["ROLLED"], Value::Null, "{record}");
    assert_eq!(record["generation"], 0, "{record}");
    let printed = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&printed.stdout);
    assert!(
        printed.contains("stubborn: Roll to Node 1 failed"),
        "{printed}"
    );
    assert!(!daemon.data_dir.join("apps/stubborn/nodes/1").exists());

    // A crash restart, and a daemon restart, start the Node again with the
    // config it served, never the one whose Roll failed.
    let (restarted, _) = crash(&daemon, "stubborn", 1);
    assert_eq!(process_env(restarted, "ROLLED"), None);
    assert_eq!(get(&daemon, "stubborn")["nodes"][0]["generation"], 0);
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    let restored = get(&daemon, "stubborn");
    assert_eq!(restored["env"], json!({}), "{restored}");
    assert_eq!(restored["nodes"][0]["generation"], 0, "{restored}");
    assert_eq!(process_env(pids(&restored)[0], "ROLLED"), None);

    // An update its Node runs without a Roll clears a failed one.
    let (status, _) = daemon.request(
        "PATCH",
        "/apps/stubborn",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 409);
    assert_eq!(get(&daemon, "stubborn")["roll"]["state"], "failed");
    let back = update(&daemon, "stubborn", json!({ "env": {} }));
    assert!(back.get("roll").is_none(), "{back}");
}

#[test]
fn a_roll_whose_node_never_serves_keeps_the_old_node_serving() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            roll_timeout_seconds: Some(10),
            ..DaemonConfig::default()
        },
    );
    let app = create(&daemon, json!({ "name": "slow" }));
    deploy(&daemon, "slow", counter());
    let first = pids(&app)[0];
    let port = app["port"].as_u64().unwrap();
    assert_eq!(count(&daemon, port), 1);

    // A new Node's read of the Fleet's Deployment pointer hangs, so it runs
    // but never serves (a refused read would make it exit at boot instead).
    // The proxy can't tell Nodes apart, so the old Node's own poll of the
    // pointer (every 30 s) hangs too should it fall inside the Roll's 10 s;
    // it keeps serving the Deployment it has meanwhile.
    proxy.hold_matching("deploy/current.json");
    let (rolling, (status, body)) = std::thread::scope(|scope| {
        let patch = scope.spawn(|| {
            daemon.request(
                "PATCH",
                "/apps/slow",
                Some(json!({ "env": { "ROLLED": "yes" } })),
            )
        });
        // Meanwhile status flags the Roll, its new Node beside the old one,
        // and the memory the two overcommit.
        let rolling = wait_until("the Roll in status", NODE_TIMEOUT, || {
            let (_, status) = daemon.request("GET", "/status", None);
            let app = status["apps"][0].clone();
            (app["roll"]["state"] == "rolling").then_some(app)
        });
        (rolling, patch.join().unwrap())
    });
    assert_eq!(rolling["roll"]["generation"], 1, "{rolling}");
    assert!(
        rolling["roll"]["overcommitMb"].as_u64().unwrap() > 0,
        "{rolling}"
    );
    let nodes = rolling["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "{rolling}");
    assert_eq!(nodes[1]["generation"], 1, "{rolling}");
    assert_ne!(nodes[1]["publicPort"], port, "{rolling}");
    assert_eq!(rolling["port"], port, "{rolling}");

    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Roll to Node 1 failed"),
        "{body}"
    );
    let app = get(&daemon, "slow");
    assert_eq!(pids(&app), [first], "{app}");
    assert_eq!(app["env"], json!({}), "{app}");
    assert_eq!(app["port"], port, "{app}");
    assert_eq!(app["roll"]["state"], "failed", "{app}");
    assert_eq!(count(&daemon, port), 2);
    assert!(!daemon.data_dir.join("apps/slow/nodes/1").exists());

    // Once the pointer reads again, the same change Rolls the App.
    proxy.forward_held();
    let rolled = update(&daemon, "slow", json!({ "env": { "ROLLED": "yes" } }));
    assert_eq!(rolled["nodes"][0]["generation"], 1, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
    let moved = rolled["port"].as_u64().unwrap();
    assert_ne!(moved, port, "{rolled}");
    assert_eq!(count(&daemon, moved), 3);
    assert!(!daemon.data_dir.join("apps/slow/nodes/0").exists());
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
        json!({ "name": "pinned", "memoryMb": 512, "placementWeight": 1 }),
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
    let shared = create(&daemon, json!({ "name": "shared" }));
    assert_eq!(shared["nodes"][0]["memoryMb"], 1536, "{shared}");
    assert_eq!(shared["nodes"][0]["placementWeight"], 63, "{shared}");

    // A second one halves it. Creating it never interrupts the first, whose
    // Node takes its new share when it next starts.
    let other = create(&daemon, json!({ "name": "other" }));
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
        Some(json!({ "name": "greedy", "memoryMb": 1600 })),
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
            Some(json!({ "name": "tuned", "env": { key: "x" } })),
        );
        assert_eq!(status, 400, "{key}: {body}");
        assert!(body["error"].as_str().unwrap().contains(key), "{body}");
    }
    assert!(bucket.keys("_organism/apps").is_empty());

    create(&daemon, json!({ "name": "tuned" }));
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
        json!({ "name": "grow", "memoryMb": 256, "placementWeight": 1 }),
    );
    let original = pids(&app)[0];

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
        json!({ "name": "clean", "env": { "GREETING": "hello" } }),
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
