//! Supervision: crashed Nodes come back with backoff, changes to a running
//! App Roll it onto a new Node, and Apps share the host's budget.

mod harness;

use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, counter, free_blocks, signal, try_http_get, wait_until,
};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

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
    harness::process_environ(pid as u32)?
        .iter()
        .find_map(|entry| entry.strip_prefix(&format!("{key}=")).map(str::to_string))
}

/// Kills the App's only Node and returns the replacement's pid and how long
/// it took to start.
fn crash(daemon: &Daemon, name: &str, restarts: u64) -> (u64, Duration) {
    let pid = pids(&get(daemon, name))[0];
    let killed = Instant::now();
    signal(pid as u32, libc::SIGKILL);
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
    daemon.create_app_with(json!({ "name": "crashy", "env": { "RUST_LOG": "info" } }));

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
    let response = try_http_get(
        &format!("127.0.0.1:{port}"),
        "node.test",
        path,
        Some(NODE_TIMEOUT),
    )
    .ok()?;
    Some((response.status, response.body))
}

/// The next value of the counter `counter-0` on the Node at `port`.
fn count(daemon: &Daemon, port: u64) -> u64 {
    match node_get(port, "/?name=counter-0") {
        Some((200, body)) => body.trim().parse().unwrap(),
        answer => panic!("{answer:?}\n{}", daemon.logs()),
    }
}

#[test]
fn a_roll_hands_the_apps_durable_objects_to_a_node_of_the_next_generation() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = daemon.create_app("steady");
    daemon.commit_artifact("steady", counter());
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
fn a_roll_whose_slot_is_taken_keeps_the_old_node_and_config() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let port = free_blocks(1);
    // Something else holds the block's slot B, which the next generation's
    // Node needs.
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", port + 2)).unwrap();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        port_range: Some((port, port + 3)),
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let app = daemon.create_app("stubborn");
    let first = pids(&app)[0];

    // The App's Node holds slot A of the range's only block, and the next
    // generation's slot is taken: the change isn't applied, the old Node
    // keeps running its config, and the failure shows in the answer and in
    // status.
    let taken = format!("public port {} or operator port {}", port + 2, port + 3);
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
            && error.contains(&taken),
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
            .is_some_and(|error| error.contains(&taken)),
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
    let app = daemon.create_app("slow");
    daemon.commit_artifact("slow", counter());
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
    let pinned =
        daemon.create_app_with(json!({ "name": "pinned", "memoryMb": 512, "placementWeight": 1 }));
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
    let shared = daemon.create_app("shared");
    assert_eq!(shared["nodes"][0]["memoryMb"], 1536, "{shared}");
    assert_eq!(shared["nodes"][0]["placementWeight"], 63, "{shared}");

    // A second one halves it. Creating it never interrupts the first, whose
    // Node takes its new share when it next starts.
    let other = daemon.create_app("other");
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

    daemon.create_app("tuned");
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
fn refuses_env_keys_celld_removed_on_create_and_patch() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for key in ["CELLD_OUTPUT_GATE", "CELLD_VAR_GREETING"] {
        let (status, body) = daemon.request(
            "POST",
            "/apps",
            Some(json!({ "name": "stale", "env": { key: "1" } })),
        );
        assert_eq!(status, 400, "{key}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains(key) && error.contains("celld 0.5.0"),
            "{body}"
        );
    }
    assert!(bucket.keys("_organism/apps").is_empty());

    let app = daemon.create_app_with(json!({ "name": "stale", "env": { "STAGE": "one" } }));
    let pid = pids(&app)[0];
    for key in ["CELLD_OUTPUT_GATE", "CELLD_VAR_GREETING"] {
        let (status, body) =
            daemon.request("PATCH", "/apps/stale", Some(json!({ "env": { key: "1" } })));
        assert_eq!(status, 400, "{key}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains(key) && error.contains("celld 0.5.0"),
            "{body}"
        );
    }
    // The refused change left the App and its Node as they were.
    let unchanged = get(&daemon, "stale");
    assert_eq!(unchanged["env"], json!({ "STAGE": "one" }), "{unchanged}");
    assert_eq!(pids(&unchanged), [pid]);
}

#[test]
fn a_restored_app_keeps_env_keys_organism_now_refuses_until_a_patch_env_drops_them() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("forced");
    first.create_app("stale");
    first.stop();
    // Records written before organismd refused these keys.
    for (name, env) in [
        (
            "forced",
            json!({ "CELLD_DURABILITY": "fleet", "AWS_PROFILE": "other", "STAGE": "one" }),
        ),
        ("stale", json!({ "CELLD_OUTPUT_GATE": "1" })),
    ] {
        let key = format!("_organism/apps/{name}.json");
        let mut record: Value = serde_json::from_str(&bucket.get(&key).unwrap()).unwrap();
        record["app"]["env"] = env;
        bucket.put(&key, &record.to_string());
    }

    let second = harness.daemon(&bucket);
    // Restored once its Node starts, after every record is read.
    wait_until("App forced to be restored", NODE_TIMEOUT, || {
        let (status, _) = second.request("GET", "/apps/forced", None);
        (status == 200).then_some(())
    });
    let logs = second.logs();
    for warning in [
        "organismd: warning: App forced env sets AWS_PROFILE (controlled by organism; its Node never gets the App's value)",
        "organismd: warning: App forced env sets CELLD_DURABILITY (controlled by organism; its Node never gets the App's value)",
        "organismd: warning: App stale env sets CELLD_OUTPUT_GATE (removed in celld 0.5.0); its Node won't start until a PATCH removes it",
    ] {
        assert!(logs.contains(warning), "{warning}\n{logs}");
    }
    assert!(!logs.contains("skipping Registry record"), "{logs}");

    // The controlled keys stay in the App's env, but its Node runs with
    // organism's own values.
    let forced = wait_until("App forced's Node to run", NODE_TIMEOUT, || {
        let app = get(&second, "forced");
        (app["nodes"][0]["running"] == true).then_some(app)
    });
    assert_eq!(forced["env"]["CELLD_DURABILITY"], "fleet", "{forced}");
    let pid = pids(&forced)[0];
    assert_eq!(
        process_env(pid, "CELLD_DURABILITY").as_deref(),
        Some("bucket")
    );
    assert_eq!(process_env(pid, "AWS_PROFILE"), None);
    assert_eq!(process_env(pid, "STAGE").as_deref(), Some("one"));

    // A change without `env`, and a takeover, which can't carry one, keep
    // the keys and warn again as the restore did.
    let durability = "organismd: warning: App forced env sets CELLD_DURABILITY";
    let warned = second.logs().matches(durability).count();
    // Not memoryMb: a small limit would leave the Node shedding on a busy
    // runner. A changed explicit weight Rolls the Node all the same.
    let rolled = update(&second, "forced", json!({ "placementWeight": 2 }));
    assert_eq!(rolled["placementWeight"], 2, "{rolled}");
    assert_ne!(pids(&rolled), [pid], "{rolled}");
    assert_eq!(rolled["env"]["CELLD_DURABILITY"], "fleet", "{rolled}");
    assert_eq!(second.logs().matches(durability).count(), warned + 1);
    let (status, body) = second.request(
        "POST",
        "/state/stacks/shop/stages/prod/lease",
        Some(json!({ "holder": "a deploy", "ttlSeconds": 60 })),
    );
    assert_eq!(status, 201, "acquire: {body}");
    let token = body["token"].as_str().unwrap().to_string();
    let (status, body) = second.request_with(
        "PATCH",
        "/apps/forced",
        &[
            ("Organism-Stack-Lease", &token),
            ("Organism-Stack", "shop"),
            ("Organism-Stage", "prod"),
        ],
        Some(json!({ "owner": "alchemy:shop", "adopt": true })),
    );
    assert_eq!(status, 200, "takeover: {body}");
    assert_eq!(body["owner"], "alchemy:shop", "{body}");
    assert_eq!(body["env"]["CELLD_DURABILITY"], "fleet", "{body}");
    assert_eq!(second.logs().matches(durability).count(), warned + 2);

    // celld refuses to start with the removed key.
    assert_eq!(get(&second, "stale")["env"]["CELLD_OUTPUT_GATE"], "1");
    wait_until("celld to refuse CELLD_OUTPUT_GATE", NODE_TIMEOUT, || {
        second
            .logs()
            .contains("CELLD_OUTPUT_GATE is removed")
            .then_some(())
    });
    // A change without `env` keeps the key, warning again.
    let gate = "organismd: warning: App stale env sets CELLD_OUTPUT_GATE";
    let warned = second.logs().matches(gate).count();
    let kept = update(&second, "stale", json!({ "placementWeight": 2 }));
    assert_eq!(kept["placementWeight"], 2, "{kept}");
    assert_eq!(kept["env"]["CELLD_OUTPUT_GATE"], "1", "{kept}");
    assert_eq!(second.logs().matches(gate).count(), warned + 1);
    // A change whose own env names the key is refused, as on any App.
    let (status, body) = second.request(
        "PATCH",
        "/apps/stale",
        Some(json!({ "env": { "CELLD_OUTPUT_GATE": "1", "STAGE": "two" } })),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("CELLD_OUTPUT_GATE"),
        "{body}"
    );
    // One that drops it starts the Node.
    update(&second, "stale", json!({ "env": { "STAGE": "two" } }));
    let stale = wait_until("App stale's Node to run", NODE_TIMEOUT, || {
        let app = get(&second, "stale");
        (app["nodes"][0]["running"] == true).then_some(app)
    });
    assert_eq!(stale["env"], json!({ "STAGE": "two" }), "{stale}");
    let pid = pids(&stale)[0];
    assert_eq!(process_env(pid, "CELLD_OUTPUT_GATE"), None);
    assert_eq!(process_env(pid, "STAGE").as_deref(), Some("two"));
    second.commit_artifact("stale", counter());
    assert_eq!(count(&second, stale["port"].as_u64().unwrap()), 1);
}

#[test]
fn every_node_runs_bucket_durability_which_no_app_may_change() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = daemon.create_app("durable");
    let pid = pids(&app)[0];
    assert_eq!(
        process_env(pid, "CELLD_DURABILITY").as_deref(),
        Some("bucket")
    );

    for (method, path, body) in [
        (
            "POST",
            "/apps",
            json!({ "name": "fleet", "env": { "CELLD_DURABILITY": "fleet" } }),
        ),
        (
            "PATCH",
            "/apps/durable",
            json!({ "env": { "CELLD_DURABILITY": "fleet" } }),
        ),
    ] {
        let (status, body) = daemon.request(method, path, Some(body));
        assert_eq!(status, 400, "{method} {path}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("CELLD_DURABILITY") && error.contains("controlled"),
            "{body}"
        );
    }
    assert_eq!(
        process_env(pid, "CELLD_DURABILITY").as_deref(),
        Some("bucket")
    );

    // Under `fleet`, a lone Node says it has no peer by its first Durable
    // Object write, and again every 5 minutes.
    daemon.commit_artifact("durable", counter());
    assert_eq!(count(&daemon, app["port"].as_u64().unwrap()), 1);
    std::thread::sleep(Duration::from_secs(2));
    let logs = daemon.logs();
    assert!(!logs.contains("fleet durability requested"), "{logs}");
}

#[test]
fn a_changed_limit_rolls_the_node_and_an_update_survives_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    let app =
        first.create_app_with(json!({ "name": "grow", "memoryMb": 256, "placementWeight": 1 }));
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
    let identity = identity.to_string().expose_secret().to_string();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some("a-test-token-that-is-long-enough".to_string()),
            secrets_identity: Some(identity.clone()),
            // The identity's file reaches organismd through its environment.
            secrets_identity_credential: true,
            env: vec![(
                "ORGANISM_TEST_CANARY".to_string(),
                "daemon-only".to_string(),
            )],
            ..DaemonConfig::default()
        },
    );
    let app = daemon.create_app_with(json!({ "name": "clean", "env": { "GREETING": "hello" } }));
    let pid = pids(&app)[0];

    for key in [
        "ORGANISM_TEST_CANARY",
        "ORGANISM_API_TOKEN",
        "CREDENTIALS_DIRECTORY",
    ] {
        assert_eq!(process_env(pid, key), None, "{key} reached the Node");
    }
    let environ = harness::process_environ(pid as u32).expect("read the Node's environment");
    assert!(
        !environ.iter().any(|entry| entry.contains(&identity)),
        "the secrets identity reached the Node"
    );
    // What the Node does get: the App's own env, the bucket credentials,
    // and organism's own settings.
    assert_eq!(process_env(pid, "GREETING").as_deref(), Some("hello"));
    assert_eq!(
        process_env(pid, "AWS_ACCESS_KEY_ID").as_deref(),
        Some(harness.minio.access_key.as_str())
    );
    assert!(process_env(pid, "CELLD_SHUTDOWN_TOTAL_MS").is_some());
    assert!(process_env(pid, "PATH").is_some());
    // No `celld.ltxRetentionSeconds`, so epoch GC stays off.
    assert_eq!(process_env(pid, "CELLD_LTX_RETENTION_SECS"), None);
    // Nor any of the daemon's Node limits, so celld keeps its defaults.
    for key in [
        "CELLD_IDLE_EVICT_S",
        "CELLD_MAX_RESIDENT_CELLS",
        "CELLD_MAX_REQUEST_BODY_BYTES",
    ] {
        assert_eq!(process_env(pid, key), None, "{key} reached the Node");
    }
}

#[test]
fn the_daemons_celld_defaults_reach_every_node_whose_app_sets_none() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            ltx_retention_seconds: Some(86400),
            idle_evict_seconds: Some(600),
            max_resident_cells: Some(1000),
            max_request_body_bytes: Some(104_857_600),
            ..DaemonConfig::default()
        },
    );
    let default = daemon.create_app_with(json!({ "name": "default" }));
    let own = daemon.create_app_with(json!({
        "name": "own",
        "env": {
            "CELLD_LTX_RETENTION_SECS": "600",
            "CELLD_IDLE_EVICT_S": "30",
            "CELLD_MAX_RESIDENT_CELLS": "50",
            "CELLD_MAX_REQUEST_BODY_BYTES": "1024",
        },
    }));

    let (default, own) = (pids(&default)[0], pids(&own)[0]);
    for (key, daemons, apps) in [
        ("CELLD_LTX_RETENTION_SECS", "86400", "600"),
        ("CELLD_IDLE_EVICT_S", "600", "30"),
        ("CELLD_MAX_RESIDENT_CELLS", "1000", "50"),
        ("CELLD_MAX_REQUEST_BODY_BYTES", "104857600", "1024"),
    ] {
        assert_eq!(process_env(default, key).as_deref(), Some(daemons), "{key}");
        assert_eq!(process_env(own, key).as_deref(), Some(apps), "{key}");
    }
}
