//! organismd runs each App's Node and tears it down with the App.

mod harness;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::Duration;

use harness::{
    CELLD_VERSION, DaemonConfig, GatedCelld, Harness, TestBucket, process_alive, wait_until,
};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

fn create_app(daemon: &harness::Daemon, name: &str) -> Value {
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": name })));
    assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
    body
}

fn only_node(app: &Value) -> &Value {
    let nodes = app["nodes"].as_array().expect("nodes is an array");
    assert_eq!(nodes.len(), 1, "{app}");
    &nodes[0]
}

/// Waits until the Node has reached the bucket through its Prefix.
fn wait_for_prefix(bucket: &TestBucket, app: &str) {
    wait_until(&format!("objects under Prefix {app}"), NODE_TIMEOUT, || {
        (!bucket.keys(app).is_empty()).then_some(())
    });
}

#[test]
fn refuses_to_start_when_celld_version_differs() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            celld_version: "0.0.1".to_string(),
            ..DaemonConfig::default()
        },
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "celld on PATH is version {CELLD_VERSION}, but the config pins 0.0.1"
        )),
        "{stderr}"
    );
}

#[test]
fn creating_an_app_runs_its_node_until_the_app_is_deleted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    let created = create_app(&daemon, "shop");
    assert_eq!(created["name"], "shop");
    assert_eq!(created.get("hosts"), None, "{created}");
    let node = only_node(&created);
    assert_eq!(node["running"], true);
    assert_eq!(node["id"], "shop.0");
    let pid = node["pid"].as_u64().unwrap() as u32;
    assert!(node["publicPort"].as_u64().unwrap() > 0);
    // celld announces its internal listener only once a Deployment exists.
    assert_eq!(node["internalPort"], Value::Null);
    assert!(process_alive(pid));

    // The Node runs against its own Prefix, waiting for a first Deployment,
    // and its output reaches organismd's prefixed with its App and name.
    wait_for_prefix(&bucket, "shop");
    daemon.wait_for_log("[shop/0]", NODE_TIMEOUT);
    daemon.wait_for_log("awaiting_initial_deployment", NODE_TIMEOUT);
    let (status, fetched) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200);
    assert_eq!(only_node(&fetched)["running"], true);

    let listed = daemon.organismctl(&["status"]);
    assert!(listed.status.success(), "{listed:?}");
    let listed = String::from_utf8_lossy(&listed.stdout);
    let row = listed
        .lines()
        .find(|line| line.starts_with("shop/0 "))
        .unwrap_or_else(|| panic!("no row for shop/0:\n{listed}"));
    assert!(row.contains(&pid.to_string()), "{listed}");
    assert!(row.contains("no Deployment"), "{listed}");

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert!(!process_alive(pid), "the Node outlived its App");
    assert_eq!(bucket.keys("shop"), Vec::<String>::new());
    let (status, _) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 404);
    assert!(!daemon.data_dir.join("apps/shop").exists());
}

#[test]
fn deleting_an_app_keeps_other_prefixes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    create_app(&daemon, "blog");
    create_app(&daemon, "blog-2");
    wait_for_prefix(&bucket, "blog");
    wait_for_prefix(&bucket, "blog-2");

    let (status, body) = daemon.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{body}");
    assert!(bucket.keys("blog").is_empty());
    assert!(!bucket.keys("blog-2").is_empty());
    let (_, remaining) = daemon.request("GET", "/apps/blog-2", None);
    assert_eq!(only_node(&remaining)["running"], true);
}

#[test]
fn a_deployed_node_announces_its_internal_port_and_drains_on_delete() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let created = create_app(&daemon, "hello");
    let public_port = only_node(&created)["publicPort"].as_u64().unwrap();

    deploy(&harness, &bucket, "hello");

    let internal = wait_until("the internal port", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/hello", None);
        only_node(&app)["internalPort"].as_u64()
    });
    assert!(internal > 0);
    assert!(get_body(public_port as u16).contains("hello from celld"));

    let (status, body) = daemon.request("DELETE", "/apps/hello", None);
    assert_eq!(status, 204, "{body}");
    assert!(bucket.keys("hello").is_empty());
    let logs = daemon.logs();
    assert!(
        logs.contains("[hello/0] organism: node exited (exit status: 0)"),
        "the Node did not drain cleanly:\n{logs}"
    );
}

#[test]
fn a_node_whose_public_port_was_taken_restarts_on_a_new_one() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let gate = GatedCelld::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            env: vec![("PATH".into(), gate.path())],
            ..DaemonConfig::default()
        },
    );
    let created = create_app(&daemon, "taken");
    let first = only_node(&created).clone();
    let taken_port = first["publicPort"].as_u64().unwrap();

    // Another process claims the port after organismd picked it but before
    // celld, which binds it as it starts, could.
    let _squatter = TcpListener::bind(("127.0.0.1", taken_port as u16)).unwrap();
    gate.open();
    deploy(&harness, &bucket, "taken");

    let node = wait_until("the Node to move to a new port", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/taken", None);
        let node = only_node(&app).clone();
        (node["publicPort"] != taken_port && node["internalPort"].is_u64()).then_some(node)
    });
    assert_eq!(node["running"], true, "{node}");
    assert_ne!(node["pid"], first["pid"]);
    assert_eq!(node["error"], Value::Null, "{node}");
    assert!(get_body(node["publicPort"].as_u64().unwrap() as u16).contains("hello from celld"));
    let logs = daemon.logs();
    assert!(
        logs.contains(&format!(
            "[taken/0] organism: public port 127.0.0.1:{taken_port} was taken"
        )) && logs.contains("[taken/0] organism: restarted on public port"),
        "{logs}"
    );
}

fn kill(pid: u64) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Kills the Node `pid` and holds its public `port` once the kernel lets it
/// go, before the crash backoff restarts the Node. celld binds `--listen` as
/// it starts, so a running Node's port can't be held.
fn kill_and_hold(pid: u64, port: u64) -> TcpListener {
    kill(pid);
    wait_until("the killed Node to free its port", NODE_TIMEOUT, || {
        TcpListener::bind(("127.0.0.1", port as u16)).ok()
    })
}

/// Waits until the App's Node is a running process other than `pid` that
/// serves its Deployment, and returns it.
fn restarted(daemon: &harness::Daemon, app: &str, pid: &Value) -> Value {
    wait_until("the Node to restart", NODE_TIMEOUT, || {
        let (_, body) = daemon.request("GET", &format!("/apps/{app}"), None);
        let node = only_node(&body).clone();
        (node["pid"] != *pid && node["running"] == true && node["internalPort"].is_u64())
            .then_some(node)
    })
}

#[test]
fn a_crashed_node_restarts_as_itself_on_its_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "steady");
    deploy(&harness, &bucket, "steady");
    let first = wait_until("the Node to serve", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/steady", None);
        let node = only_node(&app).clone();
        node["internalPort"].is_u64().then_some(node)
    });
    let port = first["publicPort"].as_u64().unwrap();
    assert!(get_body(port as u16).contains("hello from celld"));

    kill(first["pid"].as_u64().unwrap());
    let node = restarted(&daemon, "steady", &first["pid"]);
    assert_eq!(node["restarts"], 1, "{node}");
    assert_eq!(node["generation"], 0, "{node}");
    assert_eq!(node["id"], "steady.0", "{node}");
    assert_eq!(node["publicPort"], port, "{node}");
    assert_eq!(node["error"], Value::Null, "{node}");
    assert!(daemon.data_dir.join("apps/steady/nodes/0/watch").is_dir());
    assert!(get_body(port as u16).contains("hello from celld"));
}

#[test]
fn a_commit_keeps_the_nodes_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let created = create_app(&daemon, "kept");
    let first = only_node(&created).clone();

    for greeting in ["first", "second"] {
        let (status, artifact) = daemon.request(
            "POST",
            "/artifacts",
            Some(json!({
                "module": {
                    "name": "worker.js",
                    "content": format!("export default {{ fetch() {{ return new Response('{greeting}'); }} }};"),
                },
                "config": { "compatibility_date": "2026-09-01" },
            })),
        );
        assert_eq!(status, 201, "{artifact}");
        let (status, committed) = daemon.request(
            "POST",
            "/apps/kept/commit",
            Some(json!({ "artifact": artifact["id"] })),
        );
        assert_eq!(status, 200, "{committed}\n{}", daemon.logs());
        let (_, app) = daemon.request("GET", "/apps/kept", None);
        let node = only_node(&app);
        assert_eq!(node["pid"], first["pid"], "{node}");
        assert_eq!(node["generation"], 0, "{node}");
        assert_eq!(node["publicPort"], first["publicPort"], "{node}");
        let port = first["publicPort"].as_u64().unwrap() as u16;
        wait_until("the Node to serve the Commit", NODE_TIMEOUT, || {
            (try_get_body(port).as_deref() == Some(greeting)).then_some(())
        });
    }
}

/// The public port the App's Registry record names.
fn recorded_port(bucket: &TestBucket, app: &str) -> Option<u64> {
    let record: Value =
        serde_json::from_str(&bucket.get(&format!("_organism/apps/{app}.json"))?).ok()?;
    record["port"].as_u64()
}

#[test]
fn a_restarted_daemon_starts_each_node_on_its_recorded_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut first = harness.daemon_with(&bucket, config());
    let kept = only_node(&create_app(&first, "kept"))["publicPort"]
        .as_u64()
        .unwrap();
    let taken = only_node(&create_app(&first, "taken"))["publicPort"]
        .as_u64()
        .unwrap();
    assert_eq!(recorded_port(&bucket, "kept"), Some(kept));
    assert_eq!(recorded_port(&bucket, "taken"), Some(taken));
    deploy(&harness, &bucket, "kept");
    wait_until("the Node to serve", NODE_TIMEOUT, || {
        try_get_body(kept as u16).filter(|body| body.contains("hello from celld"))
    });
    first.stop();

    // Something else holds one App's port while organismd is down.
    let _squatter = TcpListener::bind(("127.0.0.1", taken as u16)).unwrap();
    let second = harness.daemon_with(&bucket, config());
    let node = wait_until("the restored Nodes", NODE_TIMEOUT, || {
        let (_, kept_app) = second.request("GET", "/apps/kept", None);
        let (_, taken_app) = second.request("GET", "/apps/taken", None);
        let kept_node = kept_app["nodes"].get(0)?.clone();
        let taken_node = taken_app["nodes"].get(0)?.clone();
        (kept_node["running"] == true && taken_node["running"] == true)
            .then_some((kept_node, taken_node))
    });
    let (kept_node, taken_node) = node;
    assert_eq!(kept_node["publicPort"], kept, "{kept_node}");
    assert_eq!(kept_node["generation"], 0, "{kept_node}");
    wait_until("the restored Node to serve", NODE_TIMEOUT, || {
        try_get_body(kept as u16).filter(|body| body.contains("hello from celld"))
    });

    // The App whose port was taken starts on a new one and records it.
    let moved = taken_node["publicPort"].as_u64().unwrap();
    assert_ne!(moved, taken, "{taken_node}");
    assert_eq!(taken_node["error"], Value::Null, "{taken_node}");
    wait_until("the new port in the Registry", NODE_TIMEOUT, || {
        (recorded_port(&bucket, "taken") == Some(moved)).then_some(())
    });
    assert_eq!(recorded_port(&bucket, "kept"), Some(kept));
    let logs = second.logs();
    assert!(
        logs.contains(&format!(
            "[taken/0] organism: started on public port 127.0.0.1:{moved}, since {taken} was taken"
        )),
        "{logs}"
    );
}

#[test]
fn a_restart_whose_port_was_taken_moves_to_a_new_one() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let created = create_app(&daemon, "moved");
    let first = only_node(&created).clone();
    let taken_port = first["publicPort"].as_u64().unwrap();

    // Another process takes the port while the Node is down.
    let _squatter = kill_and_hold(first["pid"].as_u64().unwrap(), taken_port);
    let node = wait_until("the Node to restart", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/moved", None);
        let node = only_node(&app).clone();
        (node["pid"] != first["pid"] && node["running"] == true).then_some(node)
    });
    assert_ne!(node["publicPort"], taken_port, "{node}");
    assert_eq!(node["generation"], 0, "{node}");
    assert_eq!(node["restarts"], 1, "{node}");
    assert_eq!(node["error"], Value::Null, "{node}");
    let logs = daemon.logs();
    assert!(
        logs.contains(&format!(
            "[moved/0] organism: restarted (1) on public port 127.0.0.1:{}, since 127.0.0.1:{taken_port} was taken",
            node["publicPort"]
        )),
        "{logs}"
    );

    deploy(&harness, &bucket, "moved");
    let served = restarted(&daemon, "moved", &first["pid"]);
    assert_eq!(served["pid"], node["pid"], "{served}");
    assert!(get_body(node["publicPort"].as_u64().unwrap() as u16).contains("hello from celld"));
}

/// Two adjacent loopback ports nothing is bound to, above organismd's
/// default `celld.portRange` and below Linux's ephemeral range, so neither
/// another test's Nodes nor a client socket takes them.
fn free_pair() -> (u16, u16) {
    let seed = u64::from(std::process::id())
        ^ u64::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
        );
    (0..2700)
        .map(|step| 30000 + ((seed + step) % 2700) as u16)
        .find(|first| {
            TcpListener::bind(("127.0.0.1", *first)).is_ok()
                && TcpListener::bind(("127.0.0.1", first + 1)).is_ok()
        })
        .map(|first| (first, first + 1))
        .expect("two free adjacent ports in 30000-32700")
}

#[test]
fn an_exhausted_port_range_fails_only_the_node_that_needs_a_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (first, last) = free_pair();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            port_range: Some((first, last)),
            ..DaemonConfig::default()
        },
    );
    let kept = only_node(&create_app(&daemon, "kept")).clone();
    let stuck = only_node(&create_app(&daemon, "stuck")).clone();
    let mut ports = [&kept, &stuck].map(|node| node["publicPort"].as_u64().unwrap() as u16);
    ports.sort();
    assert_eq!(ports, [first, last]);

    // A third App finds no port left, and isn't created.
    let range = format!("celld.portRange {first}-{last} has no free port");
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "third" })));
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains(&range), "{body}");
    let (status, _) = daemon.request("GET", "/apps/third", None);
    assert_eq!(status, 404);

    // A Node whose port something else takes while it restarts has nowhere
    // to go, and says so in status; the other App's Node runs on.
    let stuck_port = stuck["publicPort"].as_u64().unwrap();
    let squatter = kill_and_hold(stuck["pid"].as_u64().unwrap(), stuck_port);
    let failed = wait_until("the restart to fail", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/stuck", None);
        let node = only_node(&app).clone();
        node["error"]
            .as_str()
            .is_some_and(|error| error.contains(&range))
            .then_some(node)
    });
    assert_eq!(failed["running"], false, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .starts_with("restart failed: "),
        "{failed}"
    );
    let (_, app) = daemon.request("GET", "/apps/kept", None);
    let node = only_node(&app);
    assert_eq!(node["pid"], kept["pid"], "{node}");
    assert_eq!(node["running"], true, "{node}");
    assert_eq!(node["error"], Value::Null, "{node}");

    // Once the port is free again, the retried restart takes it back.
    drop(squatter);
    let node = wait_until("the Node to restart on its port", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/stuck", None);
        let node = only_node(&app).clone();
        (node["pid"] != stuck["pid"] && node["running"] == true).then_some(node)
    });
    assert_eq!(node["publicPort"], stuck_port, "{node}");
    assert_eq!(node["error"], Value::Null, "{node}");
}

#[test]
fn an_app_restored_into_an_exhausted_port_range_waits_for_a_port_in_status() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let (first, last) = free_pair();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        port_range: Some((first, last)),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    // "alpha" restores first, so its fallback would reach "beta"'s port
    // before beta's Node starts, were recorded ports not counted as taken.
    let stuck = only_node(&create_app(&daemon, "alpha"))["publicPort"]
        .as_u64()
        .unwrap();
    let kept = only_node(&create_app(&daemon, "beta"))["publicPort"]
        .as_u64()
        .unwrap();
    daemon.stop();

    // Something else holds alpha's port while organismd is down, and beta
    // holds the range's only other one.
    let squatter = TcpListener::bind(("127.0.0.1", stuck as u16)).unwrap();
    let daemon = harness.daemon_with(&bucket, config());
    let range = format!("celld.portRange {first}-{last} has no free port");
    let app = wait_until("alpha to report its start error", NODE_TIMEOUT, || {
        let (status, app) = daemon.request("GET", "/apps/alpha", None);
        (status == 200 && (app["startError"].as_str()).is_some_and(|error| error.contains(&range)))
            .then_some(app)
    });
    assert_eq!(app["nodes"], json!([]), "{app}");
    assert_eq!(app["port"], stuck, "{app}");
    let (_, status) = daemon.request("GET", "/status", None);
    let listed = (status["apps"].as_array().unwrap().iter())
        .find(|app| app["name"] == "alpha")
        .unwrap_or_else(|| panic!("alpha is missing from status: {status}"));
    assert!(listed["startError"].is_string(), "{listed}");
    let (_, beta) = daemon.request("GET", "/apps/beta", None);
    let node = only_node(&beta);
    assert_eq!(node["publicPort"], kept, "{node}");
    assert_eq!(node["running"], true, "{node}");
    assert_eq!(beta.get("startError"), None, "{beta}");

    // With no Node to serve it, a Commit is refused, naming why, and
    // deploys nothing.
    let (status, artifact) = daemon.request(
        "POST",
        "/artifacts",
        Some(json!({
            "module": {
                "name": "worker.js",
                "content": "export default { fetch() { return new Response('alpha'); } };",
            },
            "config": { "compatibility_date": "2026-09-01" },
        })),
    );
    assert_eq!(status, 201, "{artifact}");
    let (status, body) = daemon.request(
        "POST",
        "/apps/alpha/commit",
        Some(json!({ "artifact": artifact["id"] })),
    );
    assert_eq!(status, 409, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("App alpha has no Node to serve a Commit") && error.contains(&range),
        "{body}"
    );
    let (_, app) = daemon.request("GET", "/apps/alpha", None);
    assert_eq!(app["version"], Value::Null, "{app}");

    // Once its port is free again, the retried start takes it.
    drop(squatter);
    let app = wait_until("alpha to start on its port", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/alpha", None);
        (app["nodes"].get(0)?["running"] == true).then_some(app)
    });
    assert_eq!(only_node(&app)["publicPort"], stuck, "{app}");
    assert_eq!(app.get("startError"), None, "{app}");
    assert_eq!(recorded_port(&bucket, "alpha"), Some(stuck));
    assert_eq!(recorded_port(&bucket, "beta"), Some(kept));
}

#[test]
fn a_taken_operator_port_is_not_mistaken_for_another_process() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let gate = GatedCelld::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            env: vec![("PATH".into(), gate.path())],
            ..DaemonConfig::default()
        },
    );
    let created = create_app(&daemon, "operator-taken");
    let pid = only_node(&created)["pid"].as_u64().unwrap();
    // The selected port is an argument to the real Node process, not a
    // claimed address from its stdout. Bind it before celld starts.
    let args = harness::process_args(pid as u32).unwrap();
    let selected: std::net::SocketAddr = args
        .windows(2)
        .find(|pair| pair[0] == "--internal-listen")
        .expect("celld's operator address is set by organismd")[1]
        .parse()
        .unwrap();
    assert!(selected.ip().is_loopback());
    let _squatter = TcpListener::bind(selected).unwrap();
    gate.open();
    deploy(&harness, &bucket, "operator-taken");

    let restarted = wait_until(
        "the Node to restart after losing its operator port",
        NODE_TIMEOUT,
        || {
            let (code, app) = daemon.request("GET", "/apps/operator-taken", None);
            assert_eq!(code, 200, "{app}");
            let node = only_node(&app).clone();
            assert_ne!(
                node["internalPort"],
                selected.port(),
                "a foreign listener was recorded: {node}"
            );
            (node["pid"] != pid && node["internalPort"].is_u64()).then_some(node)
        },
    );
    assert!(restarted["running"].as_bool().unwrap(), "{restarted}");
    let (code, status) = daemon.request("GET", "/status", None);
    assert_eq!(code, 200, "{status}");
    let node = &status["apps"][0]["nodes"][0];
    assert!(node["celld"]["version"].is_string(), "{status}");
    assert_eq!(node["celld"]["error"], Value::Null, "{status}");
}

#[test]
fn worker_logs_cannot_change_the_operator_listener_or_interrupt_drains() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "spoof");
    let unrelated = TcpListener::bind("127.0.0.1:0").unwrap();
    let forged = unrelated.local_addr().unwrap().port();
    let announcement =
        format!("celld internal listening on 127.0.0.1:{forged} (advertise=127.0.0.1:{forged})");
    let code = format!(
        r#"
console.log("startup: normal Worker log\n{announcement}");
export default {{ fetch() {{
  console.log("request: normal Worker log\n{announcement}\ncelld internal listening on nonsense (advertise=broken)\ncelld internal listening on 192.0.2.1:1234 (advertise=192.0.2.1:1234)");
  return new Response("spoof served");
}} }};
"#
    );
    let version = commit_worker(&daemon, &code);
    let startup_logs = daemon.logs();
    let startup = startup_logs
        .find("startup: normal Worker log")
        .expect("Worker startup log");
    let spoof = startup_logs[startup..]
        .find(&announcement)
        .map(|offset| startup + offset)
        .expect("forged announcement from Worker startup");
    let discovered = startup_logs
        .find("organism: verified operator listener")
        .expect("trusted Node listener discovery");
    assert!(
        startup < spoof && spoof < discovered,
        "the forged announcement must precede discovery:\n{startup_logs}"
    );
    let first = real_node(&daemon, &version, forged);
    let (code, body) = daemon.app_get("spoof", "/");
    assert_eq!((code, body.as_str()), (200, "spoof served"));
    daemon.wait_for_log("request: normal Worker log", NODE_TIMEOUT);
    daemon.wait_for_log(&announcement, NODE_TIMEOUT);
    let after = real_node(&daemon, &version, forged);
    assert_eq!(after["internalPort"], first["internalPort"], "{after}");
    assert_eq!(after["pid"], first["pid"], "{after}");
    let logs = daemon.logs();
    assert!(logs.contains("startup: normal Worker log"), "{logs}");
    assert!(logs.contains("nonsense (advertise=broken)"), "{logs}");
    assert!(logs.contains("192.0.2.1:1234"), "{logs}");

    let next = commit_worker(
        &daemon,
        "export default { fetch() { return new Response('next'); } };",
    );
    assert_ne!(next, version);
    real_node(&daemon, &next, forged);
    assert_eq!(daemon.app_get("spoof", "/"), (200, "next".to_string()));

    // A Roll hands the old Node's cells off, which must reach the real
    // listener after the forged log.
    let (status, rolled) = daemon.request(
        "PATCH",
        "/apps/spoof",
        Some(json!({ "env": { "ROLLED": "yes" } })),
    );
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    assert_ne!(only_node(&rolled)["pid"], first["pid"], "{rolled}");
    real_node(&daemon, &next, forged);
    let logs = daemon.logs();
    assert!(
        logs.contains("[spoof/0] organism: celld accepted Handoff shutdown"),
        "the Roll may have fallen back to SIGTERM:\n{logs}"
    );
    assert!(
        logs.contains("[spoof/0] organism: node exited (exit status: 0)"),
        "{logs}"
    );
    let (status, body) = daemon.request("DELETE", "/apps/spoof", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
}

fn commit_worker(daemon: &harness::Daemon, content: &str) -> String {
    let (status, artifact) = daemon.request(
        "POST",
        "/artifacts",
        Some(json!({
            "module": { "name": "worker.js", "content": content },
            "config": { "compatibility_date": "2026-09-01" },
        })),
    );
    assert_eq!(status, 201, "{artifact}");
    let (status, committed) = daemon.request(
        "POST",
        "/apps/spoof/commit",
        Some(json!({ "artifact": artifact["id"] })),
    );
    assert_eq!(status, 200, "{committed}\n{}", daemon.logs());
    committed["version"].as_str().unwrap().to_string()
}

fn real_node(daemon: &harness::Daemon, version: &str, forged: u16) -> Value {
    let body = wait_until(
        "the Node to report the committed Version",
        NODE_TIMEOUT,
        || {
            let (status, body) = daemon.request("GET", "/status", None);
            assert_eq!(status, 200, "{body}");
            (body["apps"][0]["converged"] == true
                && body["apps"][0]["nodes"][0]["celld"]["version"] == version)
                .then_some(body)
        },
    );
    let app = &body["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["name"] == "spoof")
        .unwrap();
    assert_eq!(app["version"], version, "{body}");
    assert_eq!(app["converged"], true, "{body}");
    let node = only_node(app);
    let port = node["internalPort"].as_u64().unwrap();
    assert_ne!(port, forged as u64, "{body}");
    assert_eq!(node["celld"]["version"], version, "{body}");
    assert_eq!(node["celld"]["error"], Value::Null, "{body}");
    node.clone()
}

#[test]
fn nodes_never_share_a_public_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    let mut ports = std::collections::HashSet::new();
    for index in 0..8 {
        let app = create_app(&daemon, &format!("app-{index}"));
        let port = only_node(&app)["publicPort"].as_u64().unwrap();
        assert!(ports.insert(port), "port {port} handed out twice");
    }
}

#[test]
fn refuses_a_socket_directory_others_can_reach() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            socket_dir_mode: 0o755,
            ..DaemonConfig::default()
        },
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("its mode is 0755, but it must be private to its owner (0700)"),
        "{stderr}"
    );
}

#[test]
fn stopping_the_daemon_stops_every_node() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let pids: Vec<u32> = ["one", "two"]
        .iter()
        .map(|name| {
            only_node(&create_app(&daemon, name))["pid"]
                .as_u64()
                .unwrap() as u32
        })
        .collect();
    wait_for_prefix(&bucket, "one");
    wait_for_prefix(&bucket, "two");

    let status = daemon.stop();

    assert!(status.success(), "{status}:\n{}", daemon.logs());
    for pid in pids {
        assert!(!process_alive(pid), "Node {pid} outlived organismd");
    }
    // Stopping the daemon isn't deleting its Apps.
    assert!(!bucket.keys("one").is_empty());
    assert!(!bucket.keys("two").is_empty());
}

#[test]
fn refuses_invalid_and_duplicate_apps() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    for body in [
        json!({ "name": "Shop" }),
        json!({ "name": "_organism" }),
        json!({ "name": "shop", "hosts": ["shop.test"] }),
        json!({ "name": "shop", "memoryMb": 0 }),
        json!({}),
    ] {
        let (status, response) = daemon.request("POST", "/apps", Some(body.clone()));
        assert_eq!(status, 400, "{body} -> {response}");
        assert!(response["error"].is_string(), "{response}");
    }

    create_app(&daemon, "shop");
    let (status, _) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 409);
    let (status, _) = daemon.request("DELETE", "/apps/missing", None);
    assert_eq!(status, 404);
}

/// Stands in for a Commit: writes a Deployment straight into the App's
/// Prefix with celld's own deploy command.
fn deploy(harness: &Harness, bucket: &TestBucket, app: &str) {
    let project = tempfile::TempDir::new().unwrap();
    std::fs::write(
        project.path().join("wrangler.json"),
        json!({
            "name": app,
            "main": "index.js",
            "no_bundle": true,
            "compatibility_date": "2026-09-01",
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        project.path().join("index.js"),
        "export default { fetch() { return new Response('hello from celld'); } };",
    )
    .unwrap();
    let deployed = Command::new("celld")
        .arg("deploy")
        .arg(project.path())
        .args(["--bucket", &format!("{}/{app}", bucket.name)])
        .args(["--endpoint", &harness.minio.endpoint])
        .args(["--region", &harness.minio.region])
        .arg("--json")
        .env("AWS_ACCESS_KEY_ID", &harness.minio.access_key)
        .env("AWS_SECRET_ACCESS_KEY", &harness.minio.secret_key)
        .output()
        .unwrap();
    assert!(deployed.status.success(), "celld deploy: {deployed:?}");
}

/// The body of a 200 answer to `GET /` on `port`, or `None` while the Node
/// doesn't answer that way yet.
fn try_get_body(port: u16) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: hello.test\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200").then(|| body.to_string())
}

fn get_body(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: hello.test\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{response}");
    body.to_string()
}
