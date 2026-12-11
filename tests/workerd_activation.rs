//! INFRA-446: workerd starts at the first Commit through the App API.

mod harness;

use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use harness::{
    DaemonConfig, Harness, counter, greeter, http_get, only_worker, process_alive, signal,
    wait_until,
};
use serde_json::{Value, json};

#[test]
fn first_commit_serves_a_worker_and_durable_object_but_a_second_cannot_roll_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);

    let app = daemon.create_app("idle");
    assert!(app["nodes"].as_array().unwrap().is_empty(), "{app}");
    assert!(app["version"].is_null(), "{app}");
    assert!(app["workers"].as_array().unwrap().is_empty(), "{app}");

    let record: Value = serde_json::from_str(
        &bucket
            .get("_organism/apps/idle.json")
            .expect("Registry record"),
    )
    .expect("valid Registry record");
    assert_eq!(record["runtime"], "workerd", "{record}");
    assert!(record["version"].is_null(), "{record}");
    assert!(record["deployed"].is_null(), "{record}");

    let mut artifact = counter();
    let worker = artifact["module"]["content"].as_str().unwrap();
    artifact["module"]["content"] = json!(worker.replace(
        "    const name =",
        "    if (new URL(request.url).pathname === '/hello') return new Response(env.GREETING);\n    const name =",
    ));
    let id = daemon.stage(artifact);
    let mut commit = only_worker("idle", &id);
    commit["vars"] = json!({ "GREETING": "hello from workerd" });
    let (status, committed) = daemon.request("POST", "/apps/idle/commit", Some(commit.clone()));
    assert_eq!(status, 200, "{committed}\n{}", daemon.logs());

    let (status, running) = daemon.request("GET", "/apps/idle", None);
    assert_eq!(status, 200, "{running}");
    assert!(!committed["version"].as_str().unwrap().is_empty());
    assert_eq!(running["version"], committed["version"]);
    assert_eq!(running["nodes"].as_array().unwrap().len(), 1, "{running}");
    let node = &running["nodes"][0];
    let pid = node["pid"].as_u64().unwrap() as u32;
    assert!(process_alive(pid));
    assert_eq!(node["running"], true, "{node}");
    assert_eq!(node["healthy"], true, "{node}");
    assert!(node["internalPort"].is_null(), "{node}");
    let address = format!("127.0.0.1:{}", running["port"]);
    assert_eq!(
        http_get(&address, "/hello"),
        (200, "hello from workerd".into())
    );
    assert_eq!(http_get(&address, "/count?name=a"), (200, "1".into()));

    let stored = bucket.get("_organism/apps/idle.json").unwrap();
    let record: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(record["version"], committed["version"]);
    assert_eq!(record["artifact"], id);
    assert_eq!(record["port"], running["port"]);
    assert_eq!(record["generation"], 0);
    assert!(record["deployed"].is_object(), "{record}");
    assert_eq!(
        record["classKeys"]["4:idle:Counter"],
        "cells:v1:4:idle:Counter"
    );

    commit["vars"] = json!({ "GREETING": "do not deploy this" });
    let (status, body) = daemon.request("POST", "/apps/idle/commit", Some(commit));
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("INFRA-448"),
        "{body}"
    );
    assert_eq!(bucket.get("_organism/apps/idle.json").unwrap(), stored);
    let (_, current) = daemon.request("GET", "/apps/idle", None);
    assert_eq!(current["nodes"][0]["pid"], pid);
    assert_eq!(
        http_get(&address, "/hello"),
        (200, "hello from workerd".into())
    );

    assert!(daemon.stop().success(), "{}", daemon.logs());
    assert!(
        !process_alive(pid),
        "workerd PID {pid} survived daemon shutdown"
    );
}

#[test]
fn registry_refusal_reaps_the_candidate_and_a_retry_only_publishes_after_ack() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let app = daemon.create_app("shop");
    let port = app["port"].as_u64().unwrap() as u16;
    let id = daemon.stage(greeter("ready"));
    let key = "_organism/apps/shop.json";
    let put = format!("PUT /{}/{key}", bucket.name);
    proxy.refuse_first_matching(&put);
    let (status, error) =
        daemon.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id)));
    assert_eq!(status, 500, "{error}");
    assert_eq!(proxy.refused_matches(), 1);
    let stored = bucket.get(key).unwrap();
    let record: Value = serde_json::from_str(&stored).unwrap();
    assert!(record["deployed"].is_null(), "{record}");
    assert!(record["version"].is_null(), "{record}");
    assert!(
        daemon.request("GET", "/apps/shop", None).1["nodes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for port in [port, port + 1] {
        assert!(
            TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "port {port} survived a refused Commit"
        );
    }

    proxy.hold_first_matching(&put);
    let committed = thread::scope(|scope| {
        let committing = scope.spawn(|| daemon.commit("shop", &id));
        wait_until("the Registry PUT", Duration::from_secs(20), || {
            proxy.holding().then_some(())
        });
        let (_, pending) = daemon.request("GET", "/apps/shop", None);
        let durable = bucket.get(key).unwrap();
        proxy.forward_held();
        assert!(pending["version"].is_null(), "{pending}");
        assert!(pending["nodes"].as_array().unwrap().is_empty(), "{pending}");
        assert_eq!(durable, stored);
        committing.join().unwrap()
    });
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], committed["version"]);
    let pid = app["nodes"][0]["pid"].as_u64().unwrap() as u32;
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", app["port"]), "/"),
        (200, "ready".into())
    );

    // A committed App is still committed after its Instance goes down.
    signal(pid, libc::SIGKILL);
    wait_until("workerd to exit", Duration::from_secs(5), || {
        (daemon.request("GET", "/apps/shop", None).1["nodes"][0]["running"] == false).then_some(())
    });
    let stored = bucket.get(key).unwrap();
    let (status, error) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &"a".repeat(64))),
    );
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("INFRA-448"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), stored);
}

#[test]
fn a_registry_record_without_a_runtime_marker_is_not_activated() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let id = daemon.stage(greeter("legacy"));
    daemon.create_app("legacy");
    assert!(daemon.stop().success(), "{}", daemon.logs());

    let key = "_organism/apps/legacy.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("runtime");
    record["version"] = json!("legacy-version");
    let stored = record.to_string();
    bucket.put(key, &stored);

    let daemon = harness.daemon(&bucket);
    let (_, app) = daemon.request("GET", "/apps/legacy", None);
    assert_eq!(app["version"], "legacy-version", "{app}");
    assert!(app["nodes"].as_array().unwrap().is_empty(), "{app}");
    assert!(
        app["startError"].as_str().unwrap().contains("INFRA-459"),
        "{app}"
    );
    let (status, error) = daemon.request(
        "POST",
        "/apps/legacy/commit",
        Some(only_worker("legacy", &id)),
    );
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("INFRA-459"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), stored);
}
