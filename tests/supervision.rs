//! Supervision: crashed Instances come back with backoff, changes to a
//! running App Roll it onto a new Instance, and Apps share the host's budget.

mod harness;

use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, Ndjson, child_pids, counter, free_blocks, only_worker,
    process_alive, signal, try_http_get, wait_until, which,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);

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

/// Creates the App `name`, commits the counter Worker and returns its view,
/// which has an Instance only once that first Commit ran.
fn committed(daemon: &Daemon, name: &str, memory_mb: Option<u64>) -> Value {
    let mut app = json!({ "name": name });
    if let Some(memory_mb) = memory_mb {
        app["memoryMb"] = json!(memory_mb);
    }
    daemon.create_app_with(app);
    daemon.commit_artifact(name, counter());
    get(daemon, name)
}

fn pids(app: &Value) -> Vec<u64> {
    app["instances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|instance| instance["pid"].as_u64().unwrap())
        .collect()
}

/// The environment variable `key` of the running process `pid`.
fn process_env(pid: u64, key: &str) -> Option<String> {
    harness::process_environ(pid as u32)?
        .iter()
        .find_map(|entry| entry.strip_prefix(&format!("{key}=")).map(str::to_string))
}

/// Kills the App's only Instance and returns the replacement's pid and how
/// long it took to start.
fn crash(daemon: &Daemon, name: &str, restarts: u64) -> (u64, Duration) {
    let pid = pids(&get(daemon, name))[0];
    let killed = Instant::now();
    signal(pid as u32, libc::SIGKILL);
    let replacement = wait_until("the Instance to restart", INSTANCE_TIMEOUT, || {
        let instance = get(daemon, name)["instances"][0].clone();
        (instance["pid"].as_u64() != Some(pid) && instance["running"] == true).then_some(instance)
    });
    assert_eq!(replacement["restarts"], restarts, "{replacement}");
    (replacement["pid"].as_u64().unwrap(), killed.elapsed())
}

#[test]
fn a_killed_instance_restarts_with_backoff() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    committed(&daemon, "crashy", None);

    let (_, first) = crash(&daemon, "crashy", 1);
    assert!(first >= Duration::from_millis(900), "{first:?}");
    let (pid, second) = crash(&daemon, "crashy", 2);
    assert!(second >= Duration::from_millis(1900), "{second:?}");

    // The replacement serves the App's Commit again.
    let app = get(&daemon, "crashy");
    assert_eq!(pids(&app), [pid], "{app}");
    assert_eq!(app["instanceHealth"]["total"], 1, "{app}");
    let (status, _) = daemon.app_get("crashy", "/?name=counter-0");
    assert_eq!(status, 200, "{}", daemon.logs());
}

/// The names in the directory `dir`.
fn names(dir: &std::path::Path) -> Vec<String> {
    (std::fs::read_dir(dir).unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn an_instance_restarts_whatever_modes_it_left_in_its_data_directory() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            data_dir: Some(data.path().to_path_buf()),
            ..DaemonConfig::default()
        },
    );
    committed(&daemon, "locked", None);

    // The sandbox doesn't cover `chmod`, so a compromised Instance can take
    // these permissions from the user it shares with organismd.
    let nodes = data.path().join("apps/locked/nodes");
    let inner = nodes.join("0/inner");
    std::fs::create_dir(&inner).unwrap();
    std::fs::write(inner.join("file"), "").unwrap();
    for (dir, mode) in [(&inner, 0), (&nodes.join("0"), 0o500), (&nodes, 0o500)] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    crash(&daemon, "locked", 1);
    assert!(!inner.exists());

    let (status, body) = daemon.request("DELETE", "/apps/locked", None);
    assert_eq!(status, 204, "{body}");
}

#[test]
fn a_restore_removes_what_other_generations_left() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    committed(&daemon, "shop", None);
    daemon.stop();

    // As a crash during a Roll leaves the candidate's.
    let kept = ["nodes", "credentials"].map(|kind| data.path().join("apps/shop").join(kind));
    for dir in &kept {
        std::fs::create_dir(dir.join("1")).unwrap();
        std::fs::write(dir.join("1/left"), "").unwrap();
    }
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    assert_eq!(daemon.app_get("shop", "/?name=counter-0").0, 200);
    for dir in &kept {
        assert_eq!(names(dir), ["0"], "{}", dir.display());
    }
}

/// A Worker that answers `ok`, except `/spin`, which never returns: workerd
/// enforces no CPU limit, so the loop holds its only thread for good.
fn spinner() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"export default { fetch(request) {
  if (new URL(request.url).pathname === "/spin") for (;;) {}
  return new Response("ok");
} };"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// Leaves the App `spinner`'s Instance at `port` in an endless loop, giving up
/// on the request that started it.
fn hang(port: u64) {
    let spin = try_http_get(
        &format!("127.0.0.1:{port}"),
        "instance.test",
        "/spin",
        Some(Duration::from_secs(1)),
    );
    assert!(spin.is_err(), "{spin:?}");
}

#[test]
fn a_hung_app_takes_a_settings_change_and_a_deploy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("spinner");
    daemon.commit_artifact("spinner", spinner());
    let app = get(&daemon, "spinner");
    let version = app["version"].clone();
    let first = pids(&app)[0];
    hang(app["port"].as_u64().unwrap());

    // What the docs give an operator to restart one App by hand: it keeps
    // its Version.
    let rolled = update(&daemon, "spinner", json!({ "memoryMb": 192 }));
    assert!(!process_alive(first as u32));
    assert_eq!(rolled["version"], version, "{rolled}");
    let port = rolled["port"].as_u64().unwrap();
    assert_eq!(instance_get(port, "/"), Some((200, "ok".into())));

    hang(port);
    daemon.commit_artifact("spinner", counter());
    let app = get(&daemon, "spinner");
    assert_ne!(app["version"], version, "{app}");
    assert_eq!(count(&daemon, app["port"].as_u64().unwrap()), 1);
}

#[test]
fn a_hung_apps_objects_can_still_be_exported() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("spinner");
    let mut artifact = counter();
    let content = artifact["module"]["content"].as_str().unwrap();
    let spins = format!(
        "{}\nimport {{ WorkerEntrypoint }} from \"cloudflare:workers\";\nexport default class extends WorkerEntrypoint {{\n  fetch(request) {{\n    if (new URL(request.url).pathname === \"/spin\") for (;;) {{}}\n    return counter.fetch(request, this.env);\n  }}\n}}",
        content.replace("export default", "const counter =")
    );
    artifact["module"]["content"] = json!(spins);
    daemon.commit_artifact("spinner", artifact);
    let port = get(&daemon, "spinner")["port"].as_u64().unwrap();
    assert_eq!(count(&daemon, port), 1);
    hang(port);

    // Killed after its time to drain, it leaves leases that the export waits for.
    let timeout = Duration::from_secs(90);
    let path = "/apps/spinner/durable-objects/Counter/export";
    let mut stream = Ndjson::post_local(&daemon.socket, path, Duration::from_secs(20));
    let lines = stream.until(timeout, |line| line["control"] == "done");
    assert_eq!(lines.last().unwrap()["started"], true, "{lines:?}");
    let end = lines.iter().find(|line| line["kind"] == "end").unwrap();
    assert_eq!(end["objects"], 1, "{end}");
    let port = get(&daemon, "spinner")["port"].as_u64().unwrap();
    assert_eq!(count(&daemon, port), 2);
}

#[test]
fn an_instance_that_stops_answering_is_killed_and_restarted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            unready_restart_seconds: Some(3),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("spinner");
    daemon.commit_artifact("spinner", spinner());
    let app = get(&daemon, "spinner");
    let pid = pids(&app)[0];
    let port = app["port"].as_u64().unwrap();
    assert_eq!(instance_get(port, "/"), Some((200, "ok".into())));

    hang(port);
    let hung = Instant::now();
    let killed = wait_until("the hung Instance's kill", INSTANCE_TIMEOUT, || {
        let instance = get(&daemon, "spinner")["instances"][0].clone();
        (instance["running"] == false).then_some(instance)
    });
    assert!(
        hung.elapsed() >= Duration::from_secs(2),
        "killed too soon: {killed}"
    );
    assert_eq!(killed["exitReason"], "unready", "{killed}");
    assert!(!process_alive(pid as u32));
    assert!(
        daemon.logs().contains("failed its readiness probe for 3s"),
        "{}",
        daemon.logs()
    );

    // After SIGKILL the replacement can also have to outlive the old
    // cluster lease before it passes readiness.
    let replacement = wait_until("the replacement Instance", Duration::from_secs(60), || {
        let instance = get(&daemon, "spinner")["instances"][0].clone();
        (instance["pid"].as_u64() != Some(pid) && instance["ready"] == true).then_some(instance)
    });
    assert_eq!(replacement["restarts"], 1, "{replacement}");
    let port = get(&daemon, "spinner")["port"].as_u64().unwrap();
    assert_eq!(instance_get(port, "/"), Some((200, "ok".into())));
}

/// The status and body of `GET <path>` on the Instance listening on `port`,
/// or `None` when nothing answers there.
fn instance_get(port: u64, path: &str) -> Option<(u16, String)> {
    let response = try_http_get(
        &format!("127.0.0.1:{port}"),
        "instance.test",
        path,
        Some(INSTANCE_TIMEOUT),
    )
    .ok()?;
    Some((response.status, response.body))
}

/// The next value of the counter `counter-0` on the Instance at `port`.
fn count(daemon: &Daemon, port: u64) -> u64 {
    match instance_get(port, "/?name=counter-0") {
        Some((200, body)) => body.trim().parse().unwrap(),
        answer => panic!("{answer:?}\n{}", daemon.logs()),
    }
}

#[test]
fn a_roll_hands_the_apps_durable_objects_to_an_instance_of_the_next_generation() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = committed(&daemon, "steady", None);
    let first = pids(&app)[0];
    let old_port = app["port"].as_u64().unwrap();
    for expected in 1..=3 {
        assert_eq!(count(&daemon, old_port), expected);
    }

    // A changed memory limit Rolls the App: the old Instance keeps serving
    // until an Instance of the next generation, on its own port, serves,
    // then hands it its Durable Objects. Requests meanwhile go to another
    // counter, since a handoff can catch an in-flight write and blur its
    // count.
    let done = std::sync::atomic::AtomicBool::new(false);
    let (rolled, answers) = std::thread::scope(|scope| {
        let requests = scope.spawn(|| {
            let mut answers = Vec::new();
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                answers.push(instance_get(old_port, "/?name=counter-1"));
                std::thread::sleep(Duration::from_millis(50));
            }
            answers
        });
        let rolled = update(&daemon, "steady", json!({ "memoryMb": 192 }));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        (rolled, requests.join().unwrap())
    });
    // The old Instance answered every request it took until it handed off;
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
    assert_ne!(rolled_pids[0], first, "the Instance is replaced");
    assert!(!harness::process_alive(first as u32));
    let instance = &rolled["instances"][0];
    assert_eq!(instance["generation"], 1, "{rolled}");
    let port = rolled["port"].as_u64().unwrap();
    assert_ne!(port, old_port, "{rolled}");
    assert_eq!(instance["publicPort"], port, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
    assert_eq!(count(&daemon, port), 4);
}

#[test]
fn a_new_app_skips_a_block_whose_second_slot_is_taken() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let first = free_blocks(2);
    // Something else holds the first block's slot B, so an App there could
    // start but never Roll.
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", first + 2)).unwrap();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            port_range: Some((first, first + 7)),
            ..DaemonConfig::default()
        },
    );
    let app = committed(&daemon, "roomy", None);
    assert_eq!(app["port"], first + 4, "{app}");
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "cramped" })));
    assert_eq!(status, 409, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("has no free port block"), "{error}");

    let rolled = update(&daemon, "roomy", json!({ "memoryMb": 192 }));
    assert_eq!(rolled["port"], first + 6, "{rolled}");
}

#[test]
fn a_roll_whose_slot_is_taken_keeps_the_old_instance_and_config() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let port = free_blocks(1);
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        port_range: Some((port, port + 3)),
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let app = committed(&daemon, "stubborn", None);
    let first = pids(&app)[0];
    assert_eq!(app["port"], port, "{app}");
    // Something else takes the block's slot B, which the next generation's
    // Instance needs, once the App has the block.
    let squatter = std::net::TcpListener::bind(("127.0.0.1", port + 2)).unwrap();

    // The App's Instance holds slot A of the range's only block, and the
    // next generation's slot is taken: the change isn't applied, the old
    // Instance keeps running its config, and the failure shows in the answer.
    let (status, body) =
        daemon.request("PATCH", "/apps/stubborn", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains(&format!("public port {}", port + 2)) && error.contains("is taken"),
        "{error}"
    );
    let app = get(&daemon, "stubborn");
    assert_eq!(pids(&app), [first], "{app}");
    assert_eq!(app["instances"][0]["generation"], 0, "{app}");
    assert_eq!(app["port"], port, "{app}");
    assert_eq!(app["memoryMb"], Value::Null, "{app}");
    assert!(app.get("roll").is_none(), "{app}");
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/stubborn.json").unwrap()).unwrap();
    assert_eq!(record["app"]["memoryMb"], Value::Null, "{record}");
    assert_eq!(record["generation"], 0, "{record}");
    assert_eq!(count(&daemon, port as u64), 1);

    // A crash restart, and a daemon restart, start the Instance again with
    // the config it served, never the one whose Roll failed.
    let (_, _) = crash(&daemon, "stubborn", 1);
    assert_eq!(get(&daemon, "stubborn")["instances"][0]["generation"], 0);
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    let restored = wait_until("the restored Instance", INSTANCE_TIMEOUT, || {
        let app = get(&daemon, "stubborn");
        (app["instances"][0]["running"] == true).then_some(app)
    });
    assert_eq!(restored["memoryMb"], Value::Null, "{restored}");
    assert_eq!(restored["instances"][0]["generation"], 0, "{restored}");

    // Once the slot is free, the same change Rolls the App.
    drop(squatter);
    let rolled = update(&daemon, "stubborn", json!({ "memoryMb": 192 }));
    assert_eq!(rolled["instances"][0]["generation"], 1, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
}

#[test]
fn a_roll_whose_instance_never_acknowledges_keeps_the_old_instance_serving() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            roll_timeout_seconds: Some(5),
            ..DaemonConfig::default()
        },
    );
    let app = committed(&daemon, "slow", None);
    let first = pids(&app)[0];
    let port = app["port"].as_u64().unwrap();
    assert_eq!(count(&daemon, port), 1);

    // The replacement's Registry write hangs, so the new Instance runs but
    // the Roll is never acknowledged; the old Instance keeps serving.
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/slow.json", bucket.name));
    let (rolling, (status, body)) = std::thread::scope(|scope| {
        let patch =
            scope.spawn(|| daemon.request("PATCH", "/apps/slow", Some(json!({ "memoryMb": 192 }))));
        // Meanwhile status flags the Roll and its new Instance beside the old.
        let rolling = wait_until("the Roll in status", INSTANCE_TIMEOUT, || {
            let (_, status) = daemon.request("GET", "/status", None);
            let app = status["apps"][0].clone();
            (app["roll"]["state"] == "rolling").then_some(app)
        });
        (rolling, patch.join().unwrap())
    });
    assert_eq!(rolling["roll"]["generation"], 1, "{rolling}");
    let instances = rolling["instances"].as_array().unwrap();
    assert_eq!(instances.len(), 2, "{rolling}");
    assert_eq!(instances[1]["generation"], 1, "{rolling}");
    assert_ne!(instances[1]["publicPort"], port, "{rolling}");
    assert_eq!(rolling["port"], port, "{rolling}");

    assert!(status >= 400, "{status} {body}\n{}", daemon.logs());
    let app = get(&daemon, "slow");
    assert_eq!(pids(&app), [first], "{app}");
    assert_eq!(app["port"], port, "{app}");
    assert!(app.get("roll").is_none(), "{app}");
    assert_eq!(count(&daemon, port), 2);

    // Once the write lands, the same change Rolls the App.
    proxy.forward_held();
    let rolled = update(&daemon, "slow", json!({ "memoryMb": 192 }));
    assert_eq!(rolled["instances"][0]["generation"], 1, "{rolled}");
    assert!(rolled.get("roll").is_none(), "{rolled}");
    let moved = rolled["port"].as_u64().unwrap();
    assert_ne!(moved, port, "{rolled}");
    assert_eq!(count(&daemon, moved), 3);
}

#[test]
fn apps_split_the_host_budget() {
    // Fix the smaller boundary so the explicit limits below exceed the host
    // budget, even when CI gives other tests room for its shared cgroup
    // working set. The ceilings the shares become are checked by
    // supervisor::resources's unit tests; the harness runs `limits.mode
    // none`, which reports no Instance ceiling.
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            budget_memory_mb: Some(2048),
            ..DaemonConfig::default()
        },
    );
    let pinned = committed(&daemon, "pinned", Some(512));
    assert_eq!(pinned["memoryMb"], 512, "{pinned}");
    let pid = pids(&pinned)[0];
    committed(&daemon, "shared", None);
    committed(&daemon, "other", None);
    // Creating more Apps never interrupts the first.
    assert_eq!(pids(&get(&daemon, "pinned")), [pid]);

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
    assert_eq!(pids(&get(&daemon, "pinned")), [pid]);
    assert!(bucket.keys("_organism/apps").len() == 3);
}

#[test]
fn refuses_env_keys_organism_controls() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for key in [
        "AWS_SECRET_ACCESS_KEY",
        "AWS_PROFILE",
        "AWS_CREDENTIALS_FILE",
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
        Some(json!({ "env": { "AWS_REGION": "elsewhere" } })),
    );
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.request("PATCH", "/apps/tuned", Some(json!({ "name": "renamed" })));
    assert_eq!(status, 400, "{body}");
}

#[test]
fn a_restored_app_keeps_env_keys_organism_now_refuses_until_a_patch_env_drops_them() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    committed(&first, "forced", None);
    first.stop();
    // A record written before organismd refused these keys.
    let key = "_organism/apps/forced.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    record["app"]["env"] = json!({ "AWS_PROFILE": "other", "STAGE": "one" });
    bucket.put(key, &record.to_string());

    let second = harness.daemon(&bucket);
    let forced = wait_until("App forced to be restored", INSTANCE_TIMEOUT, || {
        let (status, app) = second.request("GET", "/apps/forced", None);
        (status == 200 && app["instances"][0]["running"] == true).then_some(app)
    });
    let warning = "organismd: warning: App forced env sets AWS_PROFILE (controlled by organism; its Instance never gets the App's value)";
    let logs = second.logs();
    assert!(logs.contains(warning), "{warning}\n{logs}");
    assert!(!logs.contains("skipping Registry record"), "{logs}");
    // The refused key stays in the App's env, but its Instance never has it.
    assert_eq!(forced["env"]["AWS_PROFILE"], "other", "{forced}");
    let pid = pids(&forced)[0];
    assert_eq!(process_env(pid, "AWS_PROFILE"), None);

    // A change without `env`, and a takeover, which can't carry one, keep
    // the key and warn again as the restore did.
    let warned = second.logs().matches(warning).count();
    let rolled = update(&second, "forced", json!({ "memoryMb": 768 }));
    assert_eq!(rolled["memoryMb"], 768, "{rolled}");
    assert_ne!(pids(&rolled), [pid], "{rolled}");
    assert_eq!(rolled["env"]["AWS_PROFILE"], "other", "{rolled}");
    assert_eq!(second.logs().matches(warning).count(), warned + 1);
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
    assert_eq!(body["env"]["AWS_PROFILE"], "other", "{body}");
    assert_eq!(second.logs().matches(warning).count(), warned + 2);

    // A change whose own env names the key is refused, as on any App.
    let (status, body) = second.request(
        "PATCH",
        "/apps/forced",
        Some(json!({ "env": { "AWS_PROFILE": "other", "STAGE": "two" } })),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("AWS_PROFILE"),
        "{body}"
    );
    // One that drops it is applied.
    let dropped = update(&second, "forced", json!({ "env": { "STAGE": "two" } }));
    assert_eq!(dropped["env"], json!({ "STAGE": "two" }), "{dropped}");
}

#[test]
fn a_changed_limit_rolls_the_instance_and_an_update_survives_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    let app = committed(&first, "grow", Some(256));
    let original = pids(&app)[0];

    // Raising the App's own limits rolls them out, though the share grows.
    let raised = update(&first, "grow", json!({ "memoryMb": 512 }));
    let raised_pid = pids(&raised)[0];
    assert_ne!(
        raised_pid, original,
        "a raised memory limit replaces the Instance"
    );

    let changed = update(&first, "grow", json!({ "env": { "STAGE": "two" } }));
    first.stop();

    let second = harness.daemon(&bucket);
    let restored = wait_until("the restored Instance", INSTANCE_TIMEOUT, || {
        let app = get(&second, "grow");
        (app["instances"][0]["running"] == true).then_some(app)
    });
    assert_eq!(restored["memoryMb"], 512, "{restored}");
    assert_eq!(restored["env"], json!({ "STAGE": "two" }), "{restored}");
    assert_eq!(pids(&restored).len(), 1, "{restored}");
    assert_ne!(pids(&changed), pids(&restored));
}

#[test]
fn an_instance_inherits_none_of_the_daemons_own_environment() {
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
    daemon.create_app_with(json!({ "name": "clean", "env": { "GREETING": "hello" } }));
    daemon.commit_artifact("clean", counter());
    let pid = pids(&get(&daemon, "clean"))[0];

    for key in [
        "ORGANISM_TEST_CANARY",
        "ORGANISM_API_TOKEN",
        "CREDENTIALS_DIRECTORY",
    ] {
        assert_eq!(process_env(pid, key), None, "{key} reached the Instance");
    }
    let environ = harness::process_environ(pid as u32).expect("read the Instance's environment");
    assert!(
        !environ.iter().any(|entry| entry.contains(&identity)),
        "the secrets identity reached the Instance"
    );
    // What the Instance does get: the bucket credentials' file and its own
    // directories, never the credentials themselves.
    assert!(process_env(pid, "AWS_CREDENTIALS_FILE").is_some());
    assert_eq!(process_env(pid, "AWS_ACCESS_KEY_ID"), None);
    assert_eq!(process_env(pid, "AWS_SECRET_ACCESS_KEY"), None);
    assert!(process_env(pid, "HOME").is_some());
}

/// A Worker whose module throws an error far longer than the stderr tail
/// organismd keeps, which workerd prints before it exits.
fn noisy_failure() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
throw new Error("first-of-stderr " + "x".repeat(1024 * 1024) + " last-of-stderr");
export default { fetch() { return new Response("never"); } };
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

#[test]
fn a_noisy_instance_leaves_a_bounded_tail_of_its_stderr() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("noisy");
    let artifact = daemon.stage(noisy_failure());

    let (status, body) = daemon.request(
        "POST",
        "/apps/noisy/commit",
        Some(only_worker("noisy", &artifact)),
    );

    // The Instance wrote a mebibyte and still exited, so its stderr was
    // drained, and the refusal quotes only the end of it.
    assert_eq!(status, 500, "{}", daemon.logs());
    let error = body.to_string();
    let head: String = error.chars().take(500).collect();
    assert!(error.len() < 80 * 1024, "{} bytes: {head}", error.len());
    assert!(error.contains("last-of-stderr"), "{head}");
    assert!(!error.contains("first-of-stderr"), "{head}");
}

/// A `workerd` whose every Instance first forks a process that inherits its
/// output and its public listener, then runs the real one.
struct ForkingWorkerd {
    dir: tempfile::TempDir,
    forked: Vec<u32>,
}

impl ForkingWorkerd {
    /// `own_group` moves the forked process out of the Instance's process group.
    fn new(own_group: bool) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let program = dir.path().join("workerd");
        let script = format!(
            "#!{bash}\n{own_group}if [ \"$1\" = serve ]; then {sleep} 60 & fi\nexec {workerd} \"$@\"\n",
            bash = which("bash").display(),
            // Job control gives each background process a group of its own.
            own_group = if own_group { "set -m\n" } else { "" },
            sleep = which("sleep").display(),
            workerd = which("workerd").display(),
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            forked: Vec::new(),
        }
    }

    fn config(&self) -> DaemonConfig {
        let path = std::env::var("PATH").unwrap();
        DaemonConfig {
            env: vec![(
                "PATH".to_string(),
                format!("{}:{path}", self.dir.path().display()),
            )],
            ..DaemonConfig::default()
        }
    }

    /// The process the App's only Instance forked.
    fn forked_by(&mut self, daemon: &Daemon, app: &str) -> u32 {
        let instance = pids(&get(daemon, app))[0] as u32;
        let children = child_pids(instance);
        assert_eq!(children.len(), 1, "{children:?}\n{}", daemon.logs());
        self.forked.push(children[0]);
        children[0]
    }
}

impl Drop for ForkingWorkerd {
    fn drop(&mut self) {
        for &pid in self.forked.iter().filter(|&&pid| process_alive(pid)) {
            signal(pid, libc::SIGKILL);
        }
    }
}

/// A Worker that answers after a second and a half, and at `/started` how many
/// such requests it has accepted.
fn slow() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
let started = 0;
export default {
  async fetch(request) {
    if (new URL(request.url).pathname === "/started") return new Response(String(started));
    started += 1;
    await new Promise((resolve) => setTimeout(resolve, 1500));
    return new Response("finished");
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

#[test]
fn nothing_an_instance_forked_outlives_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut workerd = ForkingWorkerd::new(false);
    let daemon = harness.daemon_with(&bucket, workerd.config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", slow());

    let forked = workerd.forked_by(&daemon, "shop");
    crash(&daemon, "shop", 1);
    assert!(!process_alive(forked), "it survived a crash");

    let forked = workerd.forked_by(&daemon, "shop");
    let rolled = update(&daemon, "shop", json!({ "memoryMb": 192 }));
    assert!(!process_alive(forked), "it survived a Roll");

    // A delete still drains the request the Instance accepted.
    let forked = workerd.forked_by(&daemon, "shop");
    let port = rolled["port"].as_u64().unwrap();
    let answer = std::thread::scope(|scope| {
        let request = scope.spawn(|| instance_get(port, "/"));
        wait_until("the slow request to start", INSTANCE_TIMEOUT, || {
            (instance_get(port, "/started")?.1 == "1").then_some(())
        });
        let (status, body) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 204, "{body}\n{}", daemon.logs());
        request.join().unwrap()
    });
    assert_eq!(answer, Some((200, "finished".to_string())));
    assert!(!process_alive(forked), "it survived a delete");
}

#[test]
fn a_bucket_fence_kills_what_an_instance_forked() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut workerd = ForkingWorkerd::new(false);
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            lease_ttl_seconds: Some(6),
            ..workerd.config()
        },
    );
    committed(&daemon, "shop", None);
    let forked = workerd.forked_by(&daemon, "shop");

    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"successor","expiresAt":99999999999999}"#,
    );
    assert!(!daemon.wait(Duration::from_secs(12)).success());
    assert!(!process_alive(forked), "{}", daemon.logs());
}

#[test]
fn a_process_holding_an_instances_output_open_cannot_delay_its_stop() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut workerd = ForkingWorkerd::new(true);
    let mut daemon = harness.daemon_with(&bucket, workerd.config());

    // A candidate that fails to start is refused with the end of its stderr.
    daemon.create_app("noisy");
    let artifact = daemon.stage(noisy_failure());
    let started = Instant::now();
    let (status, body) = daemon.request(
        "POST",
        "/apps/noisy/commit",
        Some(only_worker("noisy", &artifact)),
    );
    let took = started.elapsed();
    assert_eq!(status, 500, "{}", daemon.logs());
    assert!(body.to_string().contains("last-of-stderr"));
    assert!(took < Duration::from_secs(20), "{took:?}");

    for app in ["deleted", "stopped"] {
        committed(&daemon, app, None);
        workerd.forked_by(&daemon, app);
    }
    let started = Instant::now();
    let (status, body) = daemon.request("DELETE", "/apps/deleted", None);
    let took = started.elapsed();
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(took < Duration::from_secs(20), "{took:?}");

    let started = Instant::now();
    assert!(daemon.stop().success(), "{}", daemon.logs());
    let took = started.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");
}

/// Needs a delegated cgroup v2 subtree, so it runs only where an operator
/// provides one (`ORGANISM_TEST_CGROUP=1`).
#[test]
fn an_instances_cgroup_holds_what_it_forked_into_another_process_group() {
    if std::env::var("ORGANISM_TEST_CGROUP").as_deref() != Ok("1") {
        eprintln!("SKIPPED: set ORGANISM_TEST_CGROUP=1 with a delegated cgroup v2 subtree");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut workerd = ForkingWorkerd::new(true);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            limits_mode: Some("cgroup".into()),
            ..workerd.config()
        },
    );
    committed(&daemon, "shop", None);
    let cgroup_of = |pid| harness::process_cgroup(pid).expect("the process's cgroup");

    let forked = workerd.forked_by(&daemon, "shop");
    let cgroup = cgroup_of(forked);
    crash(&daemon, "shop", 1);
    assert!(!process_alive(forked), "it survived a crash");
    assert!(!cgroup.exists(), "{} was left behind", cgroup.display());

    let forked = workerd.forked_by(&daemon, "shop");
    let cgroup = cgroup_of(forked);
    update(&daemon, "shop", json!({ "memoryMb": 192 }));
    assert!(!process_alive(forked), "it survived a Roll");
    assert!(!cgroup.exists(), "{} was left behind", cgroup.display());

    let forked = workerd.forked_by(&daemon, "shop");
    let cgroup = cgroup_of(forked);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    assert!(!process_alive(forked), "it survived a delete");
    assert!(!cgroup.exists(), "{} was left behind", cgroup.display());
}
