//! Status: each App's Version, convergence and port, each Node's health,
//! restarts, backoff and what celld reports about it, through the API and
//! `organismctl status`.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, Ndjson, counter, signal, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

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
fn a_healthy_app_reports_its_version_and_converged_nodes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let before = status(&daemon);
    let shop = app(&before, "shop");
    assert_eq!(shop["version"], Value::Null, "{before}");
    assert_eq!(shop["converged"], false, "{before}");
    assert!(
        shop["nodes"][0]["celld"]["error"].is_string(),
        "no Deployment, so no operator listener yet: {before}"
    );

    let version = daemon.commit_artifact("shop", counter());
    let (code, body) = daemon.app_get("shop", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));

    let status = wait_until("the Node to report its owned cell", NODE_TIMEOUT, || {
        let status = status(&daemon);
        (app(&status, "shop")["nodes"][0]["celld"]["ownedCells"].as_u64() >= Some(1))
            .then_some(status)
    });
    assert!(status["id"].is_string(), "{status}");
    assert_eq!(status.get("hostConflicts"), None, "{status}");
    let shop = app(&status, "shop");
    assert_eq!(shop.get("hosts"), None, "{status}");
    assert_eq!(shop["port"], shop["nodes"][0]["publicPort"], "{status}");
    for worker in shop["workers"].as_array().unwrap() {
        assert!(
            worker.get("access").is_none(),
            "legacy Worker has a gate: {worker}"
        );
    }
    assert_eq!(shop["version"], version.as_str());
    assert_eq!(shop["converged"], true, "{status}");
    let node = &shop["nodes"][0];
    assert_eq!(node["running"], true, "{node}");
    assert_eq!(node["healthy"], true, "{node}");
    assert!(node["pid"].as_u64().unwrap() > 0, "{node}");
    assert_eq!(node["generation"], 0, "{node}");
    assert!(node["publicPort"].as_u64().unwrap() > 0, "{node}");
    assert!(node["internalPort"].as_u64().unwrap() > 0, "{node}");
    assert!(node["uptimeSeconds"].is_u64(), "{node}");
    assert_eq!(node["restarts"], 0, "{node}");
    assert_eq!(node["backoff"], Value::Null, "{node}");
    assert_eq!(node["celld"]["version"], version.as_str(), "{node}");
    assert!(node["celld"]["rssBytes"].as_u64().unwrap() > 0, "{node}");
    assert_eq!(node["celld"]["error"], Value::Null, "{node}");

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
    assert!(row(&text, "shop/0").contains("healthy"), "{text}");
}

#[test]
fn a_running_node_reports_its_memory_against_its_ceiling_cpu_and_pressure() {
    const TOKEN: &str = "test-status-pressure-token";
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

    // Without a Deployment celld's state can't be read, yet the Node still
    // appears, with its error and none of celld's figures.
    let before = status(&daemon);
    let celld = &app(&before, "shop")["nodes"][0]["celld"];
    assert!(celld["error"].is_string(), "{before}");
    for field in [
        "inUseBytes",
        "cpuPercent",
        "pressured",
        "memoryHeadroom",
        "shedding",
        "restoring",
        "activating",
        "capacityWaiting",
    ] {
        assert_eq!(celld[field], Value::Null, "{field}: {before}");
    }

    daemon.commit_artifact("shop", counter());
    let (code, body) = daemon.app_get("shop", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));

    // Alone on the Organism, the App's automatic share is the whole budget,
    // which is the Node's memory ceiling.
    let ceiling = Harness::memory_budget_mb();
    let reported = |status: &Value| {
        let node = &app(status, "shop")["nodes"][0];
        assert_eq!(node["memoryMb"], ceiling, "{node}");
        let celld = &node["celld"];
        assert_eq!(celld["error"], Value::Null, "{node}");
        let rss = celld["rssBytes"].as_u64().unwrap();
        let in_use = celld["inUseBytes"].as_u64().unwrap();
        assert!(in_use > 0 && in_use <= rss, "{node}");
        assert!(celld["cpuPercent"].as_f64().unwrap() >= 0.0, "{node}");
        assert_eq!(celld["pressured"], false, "{node}");
        assert!(celld["memoryHeadroom"].is_boolean(), "{node}");
        assert_eq!(celld["shedding"], Value::Null, "{node}");
        for field in ["restoring", "activating", "capacityWaiting"] {
            assert!(celld[field].is_u64(), "{field}: {node}");
        }
    };
    let status = wait_until("the Node to report its owned cell", NODE_TIMEOUT, || {
        let status = status(&daemon);
        (app(&status, "shop")["nodes"][0]["celld"]["ownedCells"].as_u64() >= Some(1))
            .then_some(status)
    });
    reported(&status);

    // `/events` carries the same figures.
    let address = daemon.remote.expect("TCP API enabled");
    let mut events = Ndjson::open(address, "/events", TOKEN, Duration::from_secs(4));
    let snapshots = events.until(Duration::from_secs(4), |status| {
        status["apps"][0]["nodes"][0]["celld"]["inUseBytes"].is_u64()
    });
    reported(snapshots.last().unwrap());
}

/// A Worker whose one Durable Object holds a database of about `?fill=` MiB
/// of random rows, so a restore of it has pages to hydrate, and answers its
/// row count.
fn filler() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export class Filler {
  constructor(state) {
    this.sql = state.storage.sql;
    this.sql.exec("CREATE TABLE IF NOT EXISTS rows (data BLOB)");
  }
  async fetch(request) {
    const fill = Number(new URL(request.url).searchParams.get("fill") ?? 0);
    for (let i = 0; i < fill * 4; i++) {
      this.sql.exec("INSERT INTO rows VALUES (randomblob(262144))");
    }
    return new Response(String(this.sql.exec("SELECT count(*) AS n FROM rows").one().n));
  }
}
export default {
  fetch(request, env) {
    return env.FILLER.get(env.FILLER.idFromName("db")).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "FILLER", "class_name": "Filler" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Filler"] }],
        },
    })
}

/// Creates App `shop` paging every restore, fills its database with about
/// `fill` MiB, then Rolls it with `CELLD_LTX_HYDRATE_MBPS` at `rate` and the
/// rest of `env`, so its new Node, with an empty data directory, restores
/// the database paged once the first request after the Roll reaches it.
/// Returns the new Node's view once it lists the cell's hydration.
fn roll_into_a_paged_restore(daemon: &Daemon, fill: u64, rate: &str, env: Value) -> Value {
    let paged = json!({ "CELLD_LTX_PAGED_MIN_MB": "0" });
    daemon.create_app_with(json!({ "name": "shop", "env": paged }));
    daemon.commit_artifact("shop", filler());
    let rows = (fill * 4).to_string();
    let (code, body) = daemon.app_get("shop", &format!("/?fill={fill}"));
    assert_eq!((code, body.as_str()), (200, rows.as_str()));

    let mut env = env;
    env["CELLD_LTX_PAGED_MIN_MB"] = json!("0");
    env["CELLD_LTX_HYDRATE_MBPS"] = json!(rate);
    let (code, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "env": env })));
    assert_eq!(code, 200, "{body}\n{}", daemon.logs());
    // celld pages a restore only once its Fleet sampler has seen every
    // live lease read paged epochs.
    wait_until("the new Node to open its paged gate", NODE_TIMEOUT, || {
        (daemon.logs().lines())
            .any(|line| {
                line.contains("[shop/1]")
                    && line.contains("paged_gate")
                    && line.contains("open=true")
            })
            .then_some(())
    });
    let (code, body) = daemon.app_get("shop", "/");
    assert_eq!((code, body.as_str()), (200, rows.as_str()));
    wait_until("the new Node to list its hydration", NODE_TIMEOUT, || {
        let status = status(daemon);
        let node = app(&status, "shop")["nodes"][0].clone();
        (node["generation"] == 1 && node["celld"]["hydration"].as_array()?.len() == 1)
            .then_some(node)
    })
}

#[test]
fn a_paged_restore_reports_its_hydration_until_it_completes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    // At 1 MiB/s each 1 MiB step waits a second, so 4 MiB hydrate for a
    // few seconds.
    let node = roll_into_a_paged_restore(&daemon, 4, "1", json!({}));
    let cell = &node["celld"]["hydration"][0];
    assert_eq!(cell["status"], "hydrating", "{node}");
    assert!(cell["cell"].is_string(), "{node}");
    assert!(cell["startedAt"].as_u64().unwrap() > 0, "{node}");
    assert!(cell["restoreObjects"].as_u64().unwrap() >= 1, "{node}");
    assert!(cell["restoreBytes"].as_u64().unwrap() > 0, "{node}");
    assert_eq!(cell["rateMbps"], 1, "{node}");
    assert_eq!(cell["completed"], Value::Null, "{node}");

    let done = wait_until("the cell to hydrate", NODE_TIMEOUT, || {
        let status = status(&daemon);
        let done = app(&status, "shop")["nodes"][0]["celld"]["hydration"][0].clone();
        (done["status"] == "complete").then_some(done)
    });
    assert_eq!(done["cell"], cell["cell"], "{done}");
    assert_eq!(done["startedAt"], cell["startedAt"], "{done}");
    let completed = &done["completed"];
    assert!(completed["pages"].as_u64().unwrap() >= 1024, "{done}");
    // More than one step, each after a second's pause.
    assert!(completed["steps"].as_u64().unwrap() >= 2, "{done}");
    assert!(completed["faults"].is_u64(), "{done}");
    assert!(completed["elapsedMs"].as_u64().unwrap() >= 1000, "{done}");
    // Every page of the cut is on disk.
    let loaded = done["loadedRatio"].as_f64().unwrap();
    assert!((0.99..=1.0).contains(&loaded), "{done}");
}

#[test]
fn a_cell_evicted_while_hydrating_reports_it_closed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    // 16 MiB at 1 MiB/s hydrate for about 16 seconds, while celld evicts a
    // cell idle for a second within a sample or two.
    let idle = json!({ "CELLD_IDLE_EVICT_S": "1" });
    let node = roll_into_a_paged_restore(&daemon, 16, "1", idle);
    let cell = node["celld"]["hydration"][0]["cell"].clone();

    let closed = wait_until("the evicted cell to close", NODE_TIMEOUT, || {
        let status = status(&daemon);
        let closed = app(&status, "shop")["nodes"][0]["celld"]["hydration"][0].clone();
        (closed["status"] == "closed").then_some(closed)
    });
    assert_eq!(closed["cell"], cell, "{closed}");
    assert_eq!(closed["completed"], Value::Null, "{closed}");
    // celld deleted the paged file with the activation.
    assert_eq!(closed["loadedRatio"], Value::Null, "{closed}");
}

#[test]
fn a_paged_restore_without_hydration_reports_it_disabled() {
    const TOKEN: &str = "test-status-hydration-token";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );

    let node = roll_into_a_paged_restore(&daemon, 4, "0", json!({}));
    let cell = &node["celld"]["hydration"][0];
    assert_eq!(cell["status"], "disabled", "{node}");
    assert_eq!(cell["rateMbps"], 0, "{node}");
    assert!(cell["restoreBytes"].as_u64().unwrap() > 0, "{node}");
    assert_eq!(cell["completed"], Value::Null, "{node}");
    // Only the pages the request read are on disk.
    let loaded = cell["loadedRatio"].as_f64().unwrap();
    assert!((0.0..1.0).contains(&loaded), "{node}");

    // `/events` carries the same hydration.
    let address = daemon.remote.expect("TCP API enabled");
    let mut events = Ndjson::open(address, "/events", TOKEN, Duration::from_secs(4));
    let snapshots = events.until(Duration::from_secs(4), |status| {
        status["apps"][0]["nodes"][0]["celld"]["hydration"][0]["status"] == "disabled"
    });
    let streamed = &snapshots.last().unwrap()["apps"][0]["nodes"][0]["celld"]["hydration"][0];
    assert_eq!(streamed["cell"], cell["cell"], "{streamed}");
}

#[test]
fn a_crash_looping_node_reports_its_restarts_and_backoff() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("crashy");

    // The first crash waits out 1s, the second 2s.
    for restarts in [1u64, 2] {
        let pid = app(&status(&daemon), "crashy")["nodes"][0]["pid"]
            .as_u64()
            .unwrap();
        signal(pid as u32, libc::SIGKILL);
        let waiting = wait_until("the Node to back off", NODE_TIMEOUT, || {
            let status = status(&daemon);
            let node = &app(&status, "crashy")["nodes"][0];
            (node["pid"] == pid && node["backoff"].is_object()).then(|| status.clone())
        });
        let crashy = app(&waiting, "crashy");
        assert_eq!(crashy["converged"], false, "{waiting}");
        let node = &crashy["nodes"][0];
        assert_eq!(node["running"], false, "{node}");
        assert_eq!(node["healthy"], false, "{node}");
        assert_eq!(node["uptimeSeconds"], Value::Null, "{node}");
        assert_eq!(node["restarts"], restarts - 1, "{node}");
        let delay = 1000 * (1 << (restarts - 1));
        assert_eq!(node["backoff"]["delayMs"], delay, "{node}");
        assert!(
            node["backoff"]["remainingMs"].as_u64().unwrap() <= delay,
            "{node}"
        );
        assert_eq!(node["celld"]["error"], "the Node isn't running", "{node}");
        if restarts == 2 {
            let text = organismctl_status(&daemon, &[]);
            assert!(row(&text, "crashy/0").contains("(backoff 2s)"), "{text}");
        }

        let restarted = wait_until("the Node to restart", NODE_TIMEOUT, || {
            let status = status(&daemon);
            let node = app(&status, "crashy")["nodes"][0].clone();
            (node["pid"] != pid && node["running"] == true).then_some(node)
        });
        assert_eq!(restarted["restarts"], restarts, "{restarted}");
        assert_eq!(restarted["backoff"], Value::Null, "{restarted}");
    }
}

#[test]
fn startup_diagnoses_the_store_and_reports_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    let status = status(&daemon);
    let diagnosis = &status["storeDiagnose"];
    assert_eq!(diagnosis["ok"], true, "{status}");
    assert_eq!(diagnosis["error"], Value::Null, "{status}");
    assert!(diagnosis["at"].as_u64().unwrap() > 0, "{status}");
    let text = organismctl_status(&daemon, &[]);
    assert!(!text.contains("Store diagnosis"), "{text}");
}

#[test]
fn a_failing_store_diagnosis_warns_and_the_daemon_still_serves() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    // Only celld diagnose's own requests: organismd's lease, Registry and
    // Nodes reach the store.
    proxy.refuse_matching(Some("store-diagnose"));
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.wait_for_log(
        "organismd: warning: celld diagnose failed on the store",
        Duration::from_secs(10),
    );

    let status = status(&daemon);
    let diagnosis = &status["storeDiagnose"];
    assert_eq!(diagnosis["ok"], false, "{status}");
    let error = diagnosis["error"].as_str().unwrap();
    assert!(!error.is_empty(), "{status}");
    assert!(!error.contains("<?xml"), "{status}");
    assert!(diagnosis["at"].as_u64().unwrap() > 0, "{status}");

    let text = organismctl_status(&daemon, &[]);
    assert!(
        text.contains(&format!("Store diagnosis: failed: {error}")),
        "{text}"
    );

    // Still serving: an App starts and answers.
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    let (code, body) = daemon.app_get("shop", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));
}
