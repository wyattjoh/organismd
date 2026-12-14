//! organismd's App lifecycle that does not depend on a Worker's behaviour:
//! API refusals, port allocation and a daemon restart or stop, against
//! workerd Instances.

mod harness;

use std::net::TcpListener;
use std::time::Duration;

use harness::{
    DaemonConfig, Harness, TestBucket, counter, free_blocks, greeter, process_alive, wait_until,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(60);

fn two_blocks() -> (u16, u16) {
    let first = free_blocks(2);
    (first, first + 7)
}

fn recorded_port(bucket: &TestBucket, app: &str) -> Option<u64> {
    let record: Value =
        serde_json::from_str(&bucket.get(&format!("_organism/apps/{app}.json"))?).ok()?;
    record["port"].as_u64()
}

fn pid_of(app: &Value) -> u32 {
    app["instances"][0]["pid"]
        .as_u64()
        .expect("a running Instance") as u32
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

    daemon.create_app("shop");
    let (status, _) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 409);
    let (status, _) = daemon.request("DELETE", "/apps/missing", None);
    assert_eq!(status, 404);
}

#[test]
fn apps_never_share_a_public_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    let mut ports = std::collections::HashSet::new();
    for index in 0..8 {
        let app = daemon.create_app(&format!("app-{index}"));
        let port = app["port"].as_u64().unwrap();
        assert!(ports.insert(port), "port {port} handed out twice");
    }
}

#[test]
fn an_exhausted_port_range_refuses_a_create_and_nothing_else() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (first, last) = two_blocks();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            port_range: Some((first, last)),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("kept");
    daemon.create_app("other");
    let id = daemon.stage(greeter("hello"));
    daemon.commit("kept", &id);

    let range = format!("portRange {first}-{last} has no free port block");
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "third" })));
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains(&range), "{body}");
    let (status, _) = daemon.request("GET", "/apps/third", None);
    assert_eq!(status, 404);
    let (_, kept) = daemon.request("GET", "/apps/kept", None);
    assert_eq!(kept["instances"][0]["running"], true, "{kept}");
    assert_eq!(kept.get("startError"), None, "{kept}");
}

#[test]
fn an_app_restored_into_an_exhausted_port_range_fails_alone_and_reports_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let (first, last) = two_blocks();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        port_range: Some((first, last)),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    // "alpha" restores first, so its fallback would reach "beta"'s block
    // before beta's Instance starts, were recorded ports not counted as taken.
    let stuck = daemon.create_app("alpha")["port"].as_u64().unwrap();
    let kept = daemon.create_app("beta")["port"].as_u64().unwrap();
    let id = daemon.stage(greeter("hello"));
    daemon.commit("alpha", &id);
    daemon.commit("beta", &id);
    daemon.stop();

    // Something else holds alpha's port while organismd is down, and beta
    // holds the range's only other block.
    let squatter = TcpListener::bind(("127.0.0.1", stuck as u16)).unwrap();
    let daemon = harness.daemon_with(&bucket, config());
    let range = format!("portRange {first}-{last} has no free port block");
    let app = wait_until("alpha to report its start error", INSTANCE_TIMEOUT, || {
        let (status, app) = daemon.request("GET", "/apps/alpha", None);
        (status == 200
            && app["startError"]
                .as_str()
                .is_some_and(|error| error.contains(&range)))
        .then_some(app)
    });
    assert_eq!(app["instances"], json!([]), "{app}");
    assert_eq!(app["port"], stuck, "{app}");
    let (_, status) = daemon.request("GET", "/status", None);
    let listed = status["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["name"] == "alpha")
        .unwrap_or_else(|| panic!("alpha is missing from status: {status}"));
    assert!(listed["startError"].is_string(), "{listed}");
    let beta = wait_until("beta to run", INSTANCE_TIMEOUT, || {
        let (_, beta) = daemon.request("GET", "/apps/beta", None);
        (beta["instances"].get(0)?["running"] == true).then_some(beta)
    });
    assert_eq!(beta["port"], kept, "{beta}");
    assert_eq!(beta.get("startError"), None, "{beta}");

    // Once its port is free again, the retried start takes it.
    drop(squatter);
    let app = wait_until("alpha to start on its port", INSTANCE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/alpha", None);
        (app["instances"].get(0)?["running"] == true).then_some(app)
    });
    assert_eq!(app["port"], stuck, "{app}");
    assert_eq!(app.get("startError"), None, "{app}");
    assert_eq!(recorded_port(&bucket, "alpha"), Some(stuck));
    assert_eq!(recorded_port(&bucket, "beta"), Some(kept));
}

#[test]
fn a_restarted_daemon_starts_each_app_on_its_recorded_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut first = harness.daemon_with(&bucket, config());
    let kept = first.create_app("kept")["port"].as_u64().unwrap();
    let taken = first.create_app("taken")["port"].as_u64().unwrap();
    assert_eq!(recorded_port(&bucket, "kept"), Some(kept));
    assert_eq!(recorded_port(&bucket, "taken"), Some(taken));
    let id = first.stage(greeter("hello"));
    first.commit("kept", &id);
    first.commit("taken", &id);
    first.stop();

    // Something else holds one App's port while organismd is down.
    let _squatter = TcpListener::bind(("127.0.0.1", taken as u16)).unwrap();
    let second = harness.daemon_with(&bucket, config());
    let (kept_app, taken_app) = wait_until("the restored Apps", INSTANCE_TIMEOUT, || {
        let (_, kept_app) = second.request("GET", "/apps/kept", None);
        let (_, taken_app) = second.request("GET", "/apps/taken", None);
        (kept_app["instances"].get(0)?["running"] == true
            && taken_app["instances"].get(0)?["running"] == true)
            .then_some((kept_app, taken_app))
    });
    assert_eq!(kept_app["port"], kept, "{kept_app}");
    assert_eq!(
        harness::http_get(&format!("127.0.0.1:{kept}"), "/"),
        (200, "hello".into())
    );

    // The App whose port was taken starts on a new one and records it.
    let moved = taken_app["port"].as_u64().unwrap();
    assert_ne!(moved, taken, "{taken_app}");
    assert_eq!(taken_app.get("startError"), None, "{taken_app}");
    wait_until("the new port in the Registry", INSTANCE_TIMEOUT, || {
        (recorded_port(&bucket, "taken") == Some(moved)).then_some(())
    });
    assert_eq!(recorded_port(&bucket, "kept"), Some(kept));
}

#[test]
fn stopping_the_daemon_stops_every_instance_and_keeps_the_apps() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let id = daemon.stage(counter());
    let pids: Vec<u32> = ["one", "two"]
        .iter()
        .map(|name| {
            daemon.create_app(name);
            daemon.commit(name, &id);
            // A Durable Object write puts objects under the App's Prefix.
            assert_eq!(daemon.app_get(name, "/?name=a"), (200, "1".into()));
            pid_of(&daemon.request("GET", &format!("/apps/{name}"), None).1)
        })
        .collect();

    let status = daemon.stop();

    assert!(status.success(), "{status}:\n{}", daemon.logs());
    for pid in pids {
        assert!(!process_alive(pid), "Instance {pid} outlived organismd");
    }
    // Stopping the daemon isn't deleting its Apps or their Prefixes.
    for name in ["one", "two"] {
        assert!(!bucket.keys(name).is_empty(), "{name}'s Prefix is empty");
        assert!(
            recorded_port(&bucket, name).is_some(),
            "{name}'s record is gone"
        );
    }
}
