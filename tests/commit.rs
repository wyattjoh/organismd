//! Staging an Artifact, Committing it to an App, and reaching the App's
//! Worker on its Node's reported port.

mod harness;

use std::time::Duration;

use harness::{Daemon, Harness, greeter, http_get, signal, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

/// Commits `artifact` to `app`, checks that the answer names both, and
/// returns the Version it deployed.
fn commit(daemon: &Daemon, app: &str, artifact: &str) -> String {
    let body = daemon.commit(app, artifact);
    assert_eq!(body["app"], app);
    assert_eq!(body["artifact"], artifact);
    body["version"]
        .as_str()
        .expect("the version is a string")
        .to_string()
}

#[test]
fn a_committed_artifact_serves_on_its_node_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let first = daemon.stage(greeter("hello v1"));
    assert_eq!(first.len(), 64, "{first}");
    assert_eq!(
        bucket.keys("_organism/artifacts"),
        [format!("_organism/artifacts/{first}.json")]
    );
    let version = commit(&daemon, "shop", &first);

    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version.as_str());
    assert_eq!(app["nodes"][0]["healthy"], true, "{app}");
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello v1".to_string()));

    let second = daemon.stage(greeter("hello v2"));
    assert_ne!(second, first);
    let next = commit(&daemon, "shop", &second);
    assert_ne!(next, version);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello v2".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], next.as_str());
}

#[test]
fn a_restored_app_serves_on_the_same_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("shop");
    let artifact = first.stage(greeter("restored"));
    let version = commit(&first, "shop", &artifact);
    let address = first.app_address("shop");
    assert_eq!(http_get(&address, "/"), (200, "restored".to_string()));
    first.stop();

    let second = harness.daemon(&bucket);
    let (_, app) = second.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version.as_str());
    assert_eq!(second.app_address("shop"), address);
    let served = wait_until("the restored App to serve", NODE_TIMEOUT, || {
        let (status, body) = second.app_get("shop", "/");
        (status == 200).then_some(body)
    });
    assert_eq!(served, "restored");
}

#[test]
fn an_apps_config_is_its_committed_artifacts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("shop");

    let (status, body) = first.request("GET", "/apps/missing/config", None);
    assert_eq!(status, 404, "{body}");
    let (status, body) = first.request("GET", "/apps/shop/config", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({ "app": "shop", "version": null, "artifact": null, "config": null })
    );
    let (_, app) = first.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], Value::Null, "{app}");

    let old = first.stage(greeter("hello v1"));
    commit(&first, "shop", &old);
    // The vars a Commit adds are its Deployment's, never the Artifact's.
    let new = first.stage(greeter("hello v2"));
    let (status, body) = first.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({ "artifacts": [new], "vars": { "ADDED": "by the Commit" } })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", first.logs());
    let version = body["version"].as_str().expect("the version is a string");

    let (status, body) = first.request("GET", "/apps/shop/config", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["app"], "shop");
    assert_eq!(body["version"], version);
    assert_eq!(body["artifact"], new.as_str());
    assert_eq!(
        body["config"],
        json!({ "compatibility_date": "2026-09-01", "vars": { "GREETING": "hello v2" } })
    );
    let (_, app) = first.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], new.as_str(), "{app}");
    first.stop();

    // The Registry record keeps it.
    let second = harness.daemon(&bucket);
    let (_, body) = second.request("GET", "/apps/shop/config", None);
    assert_eq!(body["version"], version, "{body}");
    assert_eq!(body["artifact"], new.as_str(), "{body}");
    assert_eq!(body["config"]["vars"]["GREETING"], "hello v2");
}

#[test]
fn refuses_invalid_artifacts_and_commits() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let mut escaping = greeter("x");
    escaping["module"]["name"] = "../worker.js".into();
    let mut reserved = greeter("x");
    reserved["config"]["main"] = "other.js".into();
    for artifact in [escaping, reserved, json!({ "config": {} })] {
        let (status, body) = daemon.request("POST", "/artifacts", Some(artifact.clone()));
        assert_eq!(status, 400, "{artifact} -> {body}");
        assert!(body["error"].is_string(), "{body}");
    }

    // Staging is content-addressed, so the same Worker stages once.
    let id = daemon.stage(greeter("x"));
    assert_eq!(daemon.stage(greeter("x")), id);

    let missing = "0".repeat(64);
    for (path, artifact) in [
        ("/apps/shop/commit", missing.as_str()),
        ("/apps/shop/commit", "../../shop/deploy/current"),
        ("/apps/nope/commit", id.as_str()),
    ] {
        let (status, body) = daemon.request("POST", path, Some(json!({ "artifacts": [artifact] })));
        assert_eq!(status, 404, "{path} {artifact} -> {body}");
    }

    // Until Co-hosted Workers are supported, a Commit takes exactly one.
    for artifacts in [json!([]), json!([id, id])] {
        let request = json!({ "artifacts": artifacts });
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 400, "{artifacts} -> {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("exactly one Worker Artifact"),
            "{body}"
        );
    }

    // A config celld refuses fails the Commit with celld's reason.
    let mut refused = greeter("x");
    refused["config"]["routes"] = json!(["shop.test/*"]);
    let refused = daemon.stage(refused);
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({ "artifacts": [refused] })),
    );
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("celld deploy failed"),
        "{body}"
    );
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], Value::Null);
}

/// A Worker that answers with an id it picks on its first request, so
/// responses tell apart the Nodes that served them.
fn identifier() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "let id; export default { fetch() { id ??= crypto.randomUUID(); return new Response(id); } };",
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// Resumes a stopped process however the test ends, so organismd can
/// still drain it.
struct Resume(u32);

impl Drop for Resume {
    fn drop(&mut self) {
        signal(self.0, libc::SIGCONT);
    }
}

#[test]
fn status_reports_a_frozen_node_unhealthy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = daemon.create_app("lone");
    let nodes = app["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{app}");
    assert_eq!(nodes[0]["id"], "lone.0");
    assert!(daemon.data_dir.join("apps/lone/nodes/0").is_dir());

    let artifact = daemon.stage(identifier());
    commit(&daemon, "lone", &artifact);
    let (status, served) = daemon.app_get("lone", "/");
    assert_eq!(status, 200, "{served}");

    // A Node that stops answering celld's health endpoint is reported
    // unhealthy.
    let frozen = app["nodes"][0]["pid"].as_u64().unwrap() as u32;
    signal(frozen, libc::SIGSTOP);
    let resume = Resume(frozen);
    wait_until("the Node to turn unhealthy", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["nodes"][0]["healthy"] == false).then_some(())
    });

    // Once it answers again, it is healthy and serves again.
    drop(resume);
    wait_until("the Node to turn healthy", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["nodes"][0]["healthy"] == true).then_some(())
    });
    assert_eq!(daemon.app_get("lone", "/"), (200, served));
}

#[test]
fn deleting_an_app_waits_for_its_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("race");
    let artifact = daemon.stage(greeter("racing"));

    let (committed, deleted) = std::thread::scope(|scope| {
        let committing = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/race/commit",
                Some(json!({ "artifacts": [artifact] })),
            )
        });
        // Delete once the Commit has begun its deploy.
        wait_until("the Commit to start", NODE_TIMEOUT, || {
            daemon
                .data_dir
                .join("apps/race/commits")
                .is_dir()
                .then_some(())
        });
        let deleted = daemon.request("DELETE", "/apps/race", None);
        (committing.join().unwrap(), deleted)
    });

    assert_eq!(deleted.0, 204, "{}", deleted.1);
    assert!(
        committed.0 == 200 || committed.0 == 409,
        "{committed:?}\n{}",
        daemon.logs()
    );
    // Nothing the Commit wrote outlives the App.
    assert_eq!(bucket.keys("race"), Vec::<String>::new());
    assert!(!daemon.data_dir.join("apps/race").exists());
    let (status, _) = daemon.request("GET", "/apps/race", None);
    assert_eq!(status, 404);
}
