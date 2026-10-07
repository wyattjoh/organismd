//! Status: each App's Hosts, Version and convergence, each Node's health,
//! restarts, backoff and what celld reports about it, and Host conflicts,
//! through the API and `organismctl status`.

mod harness;

use std::time::Duration;

use harness::{Daemon, Harness, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

fn create(daemon: &Daemon, name: &str, hosts: &[&str]) {
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": hosts })),
    );
    assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
}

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

/// A Worker that keeps a count in one Durable Object per `name`, so a
/// request gives its Node a cell to own.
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

fn commit(daemon: &Daemon, name: &str, artifact: Value) -> String {
    let (code, body) = daemon.request("POST", "/artifacts", Some(artifact));
    assert_eq!(code, 201, "stage: {body}");
    let (code, body) = daemon.request(
        "POST",
        &format!("/apps/{name}/commit"),
        Some(json!({ "artifact": body["id"] })),
    );
    assert_eq!(code, 200, "commit: {body}\n{}", daemon.logs());
    body["version"].as_str().unwrap().to_string()
}

fn kill(pid: u64) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[test]
fn a_healthy_app_reports_its_version_and_converged_nodes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create(&daemon, "shop", &["shop.test", "www.shop.test"]);

    let before = status(&daemon);
    let shop = app(&before, "shop");
    assert_eq!(shop["version"], Value::Null, "{before}");
    assert_eq!(shop["converged"], false, "{before}");
    assert!(
        shop["nodes"][0]["celld"]["error"].is_string(),
        "no Deployment, so no operator listener yet: {before}"
    );

    let version = commit(&daemon, "shop", counter());
    let (code, body) = daemon.ingress("shop.test", "/?name=a");
    assert_eq!((code, body.as_str()), (200, "1"));

    let status = wait_until("the Node to report its owned cell", NODE_TIMEOUT, || {
        let status = status(&daemon);
        (app(&status, "shop")["nodes"][0]["celld"]["ownedCells"].as_u64() >= Some(1))
            .then_some(status)
    });
    assert!(status["id"].is_string(), "{status}");
    assert_eq!(status["hostConflicts"], json!([]), "{status}");
    let shop = app(&status, "shop");
    assert_eq!(shop["hosts"], json!(["shop.test", "www.shop.test"]));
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
        listed.contains(&version[..12]) && listed.contains(" yes "),
        "{text}"
    );
    assert!(row(&text, "shop/0").contains("healthy"), "{text}");
}

#[test]
fn a_crash_looping_node_reports_its_restarts_and_backoff() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create(&daemon, "crashy", &["crashy.test"]);

    // The first crash waits out 1s, the second 2s.
    for restarts in [1u64, 2] {
        let pid = app(&status(&daemon), "crashy")["nodes"][0]["pid"]
            .as_u64()
            .unwrap();
        kill(pid);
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
fn a_host_conflict_names_every_claimant_and_the_winner() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create(&daemon, "old", &["shared.test", "old.test"]);
    create(&daemon, "new", &["shared.test"]);

    let contested = status(&daemon);
    assert_eq!(
        contested["hostConflicts"],
        json!([{ "host": "shared.test", "apps": ["old", "new"], "winner": "new" }]),
        "{contested}"
    );
    let json: Value = serde_json::from_str(&organismctl_status(&daemon, &["--json"])).unwrap();
    assert_eq!(json["hostConflicts"], contested["hostConflicts"]);
    let text = organismctl_status(&daemon, &[]);
    assert!(
        text.contains("Host shared.test is claimed by old, new; new wins"),
        "{text}"
    );
    assert!(
        row(&text, "old").contains("shared.test (lost to new),old.test"),
        "{text}"
    );
    assert!(row(&text, "new").ends_with(" shared.test"), "{text}");

    // Once the winner is gone, the Host is no longer contested.
    let (code, body) = daemon.request("DELETE", "/apps/new", None);
    assert_eq!(code, 204, "{body}");
    assert_eq!(status(&daemon)["hostConflicts"], json!([]));
}
