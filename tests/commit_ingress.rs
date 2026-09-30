//! Staging an Artifact, Committing it to an App, and reaching the App's
//! Worker through Ingress by Host.

mod harness;

use harness::{Daemon, Harness};
use serde_json::{Value, json};

fn create_app(daemon: &Daemon, name: &str, hosts: &[&str]) {
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": hosts })),
    );
    assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
}

/// A Worker that answers every request with its `GREETING` var, which the
/// Artifact's config sets.
fn greeter(greeting: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch(request, env) { return new Response(env.GREETING); } };",
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "GREETING": greeting },
        },
    })
}

fn stage(daemon: &Daemon, artifact: Value) -> String {
    let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
    assert_eq!(status, 201, "stage: {body}");
    body["id"].as_str().expect("the id is a string").to_string()
}

fn commit(daemon: &Daemon, app: &str, artifact: &str) -> String {
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{app}/commit"),
        Some(json!({ "artifact": artifact })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    assert_eq!(body["app"], app);
    assert_eq!(body["artifact"], artifact);
    body["version"]
        .as_str()
        .expect("the version is a string")
        .to_string()
}

#[test]
fn a_committed_artifact_serves_through_ingress() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop", &["shop.test"]);

    let (status, body) = daemon.ingress("nobody.test", "/");
    assert_eq!(status, 404, "{body}");
    let (status, body) = daemon.ingress("shop.test", "/");
    assert_eq!(status, 503, "before the first Commit: {body}");

    let first = stage(&daemon, greeter("hello v1"));
    assert_eq!(first.len(), 64, "{first}");
    assert_eq!(
        bucket.keys("_organism/artifacts"),
        [format!("_organism/artifacts/{first}.json")]
    );
    let version = commit(&daemon, "shop", &first);

    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version.as_str());
    assert_eq!(app["nodes"][0]["healthy"], true, "{app}");
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "hello v1".to_string())
    );
    // Hosts match without regard to case, as DNS names do.
    assert_eq!(
        daemon.ingress("SHOP.test", "/"),
        (200, "hello v1".to_string())
    );

    let second = stage(&daemon, greeter("hello v2"));
    assert_ne!(second, first);
    let next = commit(&daemon, "shop", &second);
    assert_ne!(next, version);
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "hello v2".to_string())
    );
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], next.as_str());

    // Ingress still refuses Hosts no App claims.
    let (status, _) = daemon.ingress("shop.test:8080", "/");
    assert_eq!(status, 404);
}

#[test]
fn the_newest_app_claiming_a_host_receives_its_traffic() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "old", &["old.test", "shared.test"]);
    create_app(&daemon, "new", &["new.test", "shared.test"]);
    let (old, new) = (
        stage(&daemon, greeter("from old")),
        stage(&daemon, greeter("from new")),
    );
    commit(&daemon, "old", &old);
    commit(&daemon, "new", &new);

    assert_eq!(
        daemon.ingress("old.test", "/"),
        (200, "from old".to_string())
    );
    assert_eq!(
        daemon.ingress("shared.test", "/"),
        (200, "from new".to_string())
    );

    // Once the newer App is gone, the older claim serves the Host again.
    let (status, body) = daemon.request("DELETE", "/apps/new", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        daemon.ingress("shared.test", "/"),
        (200, "from old".to_string())
    );
}

#[test]
fn refuses_invalid_artifacts_and_commits() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop", &["shop.test"]);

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
    let id = stage(&daemon, greeter("x"));
    assert_eq!(stage(&daemon, greeter("x")), id);

    let missing = "0".repeat(64);
    for (path, artifact) in [
        ("/apps/shop/commit", missing.as_str()),
        ("/apps/shop/commit", "../../shop/deploy/current"),
        ("/apps/nope/commit", id.as_str()),
    ] {
        let (status, body) = daemon.request("POST", path, Some(json!({ "artifact": artifact })));
        assert_eq!(status, 404, "{path} {artifact} -> {body}");
    }

    // A config celld refuses fails the Commit with celld's reason.
    let mut refused = greeter("x");
    refused["config"]["routes"] = json!(["shop.test/*"]);
    let refused = stage(&daemon, refused);
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({ "artifact": refused })),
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
