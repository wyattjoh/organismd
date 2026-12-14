//! Status: each App's Version, convergence and port, each Instance's
//! readiness, health, restarts, backoff and cgroup figures, through the API,
//! `/events` and `organismctl status`. Everything is organismd's own
//! measurement; nothing is read from the runtime's own state.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, Ndjson, counter, signal, wait_until};
use serde_json::Value;

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);

fn status(daemon: &Daemon) -> Value {
    let (code, body) = daemon.request("GET", "/status", None);
    assert_eq!(code, 200, "{body}");
    body
}

fn app<'a>(status: &'a Value, name: &str) -> &'a Value {
    status["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|app| app["name"] == name)
        .unwrap_or_else(|| panic!("no App {name} in {status}"))
}

/// `organismctl status` with `args`, which must succeed.
fn organismctl_status(daemon: &Daemon, args: &[&str]) -> String {
    let output = daemon.organismctl(&[&["status"], args].concat());
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn row<'a>(text: &'a str, start: &str) -> &'a str {
    text.lines()
        .find(|line| line.starts_with(&format!("{start} ")))
        .unwrap_or_else(|| panic!("no row for {start}:\n{text}"))
}

#[test]
fn a_ready_app_reports_its_version_and_converged_instances() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let before = status(&daemon);
    let shop = app(&before, "shop");
    assert_eq!(shop["version"], Value::Null, "{before}");
    assert_eq!(shop["converged"], false, "{before}");
    assert_eq!(shop["instances"], serde_json::json!([]), "{before}");
    assert_eq!(shop["instanceHealth"]["total"], 0, "{before}");
    assert_eq!(shop.get("nodes"), None, "{before}");

    let version = daemon.commit_artifact("shop", counter());
    let (code, body) = daemon.app_get("shop", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));

    // The 1 s `GET /ready` probe, not the runtime, says the Instance is ready.
    let status = wait_until("the Instance to be ready", INSTANCE_TIMEOUT, || {
        let status = status(&daemon);
        (app(&status, "shop")["instances"][0]["ready"] == true).then_some(status)
    });
    assert!(status["id"].is_string(), "{status}");
    let shop = app(&status, "shop");
    assert_eq!(shop["port"], shop["instances"][0]["publicPort"], "{status}");
    assert_eq!(shop["version"], version.as_str());
    assert_eq!(shop["converged"], true, "{status}");
    assert_eq!(
        shop["instanceHealth"],
        serde_json::json!({ "ready": 1, "total": 1 })
    );
    let instance = &shop["instances"][0];
    assert_eq!(instance["running"], true, "{instance}");
    assert_eq!(instance["health"], "ready", "{instance}");
    assert_eq!(instance["version"], version.as_str(), "{instance}");
    assert!(instance["pid"].as_u64().unwrap() > 0, "{instance}");
    assert_eq!(instance["generation"], 0, "{instance}");
    assert!(instance["uptimeSeconds"].is_u64(), "{instance}");
    assert_eq!(instance["restarts"], 0, "{instance}");
    assert_eq!(instance["backoff"], Value::Null, "{instance}");
    for retired in ["healthy", "celld", "internalPort", "placementWeight"] {
        assert_eq!(instance.get(retired), None, "{retired}: {instance}");
    }
    // The harness runs with `limits.mode none`: no Ceiling, no cgroup.
    assert_eq!(status["limits"]["mode"], "none", "{status}");
    assert_eq!(instance["memoryMb"], Value::Null, "{instance}");
    assert_eq!(instance["cgroup"], Value::Null, "{instance}");

    // The same status, for scripts and for people.
    let json: Value = serde_json::from_str(&organismctl_status(&daemon, &["--json"])).unwrap();
    let shop = app(&json, "shop");
    assert_eq!(shop["version"], version.as_str());
    assert_eq!(shop["converged"], true, "{json}");
    let text = organismctl_status(&daemon, &[]);
    let listed = row(&text, "shop");
    assert!(
        listed.contains(&version[..12]) && listed.ends_with(" yes"),
        "{text}"
    );
    assert!(text.contains("INSTANCE"), "{text}");
    assert!(!text.contains("NODE"), "{text}");
    assert!(row(&text, "shop/0").contains("ready"), "{text}");
}

/// Needs a delegated cgroup v2 subtree, so it runs only where an operator
/// provides one (`ORGANISM_TEST_CGROUP=1`, on strix).
#[test]
fn an_instance_reports_memory_against_its_ceiling_and_cpu() {
    const TOKEN: &str = "test-status-cgroup-token";
    if std::env::var("ORGANISM_TEST_CGROUP").as_deref() != Ok("1") {
        eprintln!("SKIPPED: set ORGANISM_TEST_CGROUP=1 with a delegated cgroup v2 subtree");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            limits_mode: Some("cgroup".into()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    let (code, body) = daemon.app_get("shop", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));

    let ceiling = Harness::memory_budget_mb();
    let reported = |status: &Value| {
        let instance = &app(status, "shop")["instances"][0];
        assert_eq!(instance["memoryMb"], ceiling, "{instance}");
        let cgroup = &instance["cgroup"];
        assert!(
            cgroup["memoryCurrentBytes"].as_u64().unwrap() > 0,
            "{instance}"
        );
        assert!(
            cgroup["memoryPeakBytes"].as_u64() >= cgroup["memoryCurrentBytes"].as_u64(),
            "{instance}"
        );
        assert_eq!(cgroup["oomKills"], 0, "{instance}");
        assert!(cgroup["cpuPercent"].as_f64().unwrap() >= 0.0, "{instance}");
    };
    // The CPU sampler's first figure arrives after one 5 s window.
    let status = wait_until("the CPU sampler", INSTANCE_TIMEOUT, || {
        let status = status(&daemon);
        app(&status, "shop")["instances"][0]["cgroup"]["cpuPercent"]
            .is_f64()
            .then_some(status)
    });
    reported(&status);

    let address = daemon.remote.expect("TCP API enabled");
    let mut events = Ndjson::open(address, "/events", TOKEN, Duration::from_secs(4));
    let snapshots = events.until(Duration::from_secs(8), |status| {
        status["apps"][0]["instances"][0]["cgroup"]["cpuPercent"].is_f64()
    });
    reported(snapshots.last().unwrap());
}

#[test]
fn events_tick_with_instances_while_subscribed() {
    const TOKEN: &str = "test-status-events-token";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());

    let address = daemon.remote.expect("TCP API enabled");
    let mut events = Ndjson::open(address, "/events", TOKEN, Duration::from_secs(7));
    let snapshots = events.until(Duration::from_secs(12), |status| {
        status["apps"][0]["instances"][0]["ready"] == true
    });
    let last = snapshots.last().unwrap();
    assert_eq!(app(last, "shop")["instanceHealth"]["ready"], 1, "{last}");
    assert_eq!(app(last, "shop").get("nodes"), None, "{last}");

    // Nothing notifies once the Instance is ready, so a snapshot whose
    // uptime has moved on by seconds can only be the 5 s tick.
    let uptime = |status: &Value| app(status, "shop")["instances"][0]["uptimeSeconds"].as_u64();
    let first = uptime(last).expect("a running Instance has an uptime");
    let later = events.until(Duration::from_secs(14), |status| {
        uptime(status).is_some_and(|seconds| seconds >= first + 3)
    });
    let ticked = later.last().unwrap();
    assert_eq!(
        app(ticked, "shop")["instanceHealth"]["ready"],
        1,
        "{ticked}"
    );
}

#[test]
fn a_stalled_instance_reports_not_ready_until_it_answers_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("slow");
    daemon.commit_artifact("slow", counter());
    wait_until("the Instance to be ready", INSTANCE_TIMEOUT, || {
        (app(&status(&daemon), "slow")["instances"][0]["ready"] == true).then_some(())
    });
    let pid = app(&status(&daemon), "slow")["instances"][0]["pid"]
        .as_u64()
        .unwrap();

    // A frozen process still runs, but its `GET /ready` probe times out.
    signal(pid as u32, libc::SIGSTOP);
    let stalled = wait_until("the Instance to be not ready", INSTANCE_TIMEOUT, || {
        let status = status(&daemon);
        let instance = app(&status, "slow")["instances"][0].clone();
        (instance["health"] == "not ready").then_some((status, instance))
    });
    let (stalled_status, instance) = stalled;
    assert_eq!(instance["running"], true, "{instance}");
    assert_eq!(instance["ready"], false, "{instance}");
    assert_eq!(
        app(&stalled_status, "slow")["instanceHealth"]["ready"],
        0,
        "{stalled_status}"
    );
    assert_eq!(
        app(&stalled_status, "slow")["converged"],
        false,
        "{stalled_status}"
    );

    signal(pid as u32, libc::SIGCONT);
    wait_until("the Instance to be ready again", INSTANCE_TIMEOUT, || {
        (app(&status(&daemon), "slow")["instances"][0]["health"] == "ready").then_some(())
    });
}

#[test]
fn a_crashed_instance_reports_backoff_then_restarts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("crashy");
    daemon.commit_artifact("crashy", counter());
    wait_until("the Instance to be ready", INSTANCE_TIMEOUT, || {
        (app(&status(&daemon), "crashy")["instances"][0]["ready"] == true).then_some(())
    });

    let pid = app(&status(&daemon), "crashy")["instances"][0]["pid"]
        .as_u64()
        .unwrap();
    signal(pid as u32, libc::SIGKILL);
    let waiting = wait_until("the Instance to back off", INSTANCE_TIMEOUT, || {
        let status = status(&daemon);
        let instance = &app(&status, "crashy")["instances"][0];
        (instance["pid"] == pid && instance["backoff"].is_object()).then_some(status)
    });
    let crashy = app(&waiting, "crashy");
    assert_eq!(crashy["converged"], false, "{waiting}");
    assert_eq!(crashy["instanceHealth"]["ready"], 0, "{waiting}");
    let instance = &crashy["instances"][0];
    assert_eq!(instance["running"], false, "{instance}");
    assert_eq!(instance["ready"], false, "{instance}");
    assert_eq!(instance["health"], "backoff", "{instance}");
    assert_eq!(instance["uptimeSeconds"], Value::Null, "{instance}");
    assert_eq!(instance["backoff"]["delayMs"], 1000, "{instance}");
    assert!(
        instance["backoff"]["remainingMs"].as_u64().unwrap() <= 1000,
        "{instance}"
    );
    assert!(
        row(&organismctl_status(&daemon, &[]), "crashy/0").contains("(backoff 1s)"),
        "{waiting}"
    );

    let restarted = wait_until("the Instance to restart", INSTANCE_TIMEOUT, || {
        let status = status(&daemon);
        let instance = app(&status, "crashy")["instances"][0].clone();
        (instance["pid"] != pid && instance["ready"] == true).then_some(instance)
    });
    assert_eq!(restarted["restarts"], 1, "{restarted}");
    assert_eq!(restarted["backoff"], Value::Null, "{restarted}");
}
