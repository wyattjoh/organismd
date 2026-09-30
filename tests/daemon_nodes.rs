//! organismd runs each App's Node and tears it down with the App.

mod harness;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::Duration;

use harness::{CELLD_VERSION, DaemonConfig, Harness, TestBucket, process_alive, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

fn create_app(daemon: &harness::Daemon, name: &str) -> Value {
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": [format!("{name}.test")] })),
    );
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
    assert_eq!(created["hosts"], json!(["shop.test"]));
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
    let daemon = harness.daemon(&bucket);
    let created = create_app(&daemon, "taken");
    let first = only_node(&created).clone();
    let taken_port = first["publicPort"].as_u64().unwrap();

    // celld binds its public port only once a Deployment exists, so another
    // process can claim it first.
    let _squatter = TcpListener::bind(("127.0.0.1", taken_port as u16)).unwrap();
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
        json!({ "name": "Shop", "hosts": ["shop.test"] }),
        json!({ "name": "_organism", "hosts": ["shop.test"] }),
        json!({ "name": "shop", "hosts": [] }),
        json!({ "name": "shop" }),
    ] {
        let (status, response) = daemon.request("POST", "/apps", Some(body.clone()));
        assert_eq!(status, 400, "{body} -> {response}");
        assert!(response["error"].is_string(), "{response}");
    }

    create_app(&daemon, "shop");
    let (status, _) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "shop", "hosts": ["other.test"] })),
    );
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
