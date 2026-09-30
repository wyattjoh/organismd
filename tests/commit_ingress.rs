//! Staging an Artifact, Committing it to an App, and reaching the App's
//! Worker through Ingress by Host.

mod harness;

use std::time::Duration;

use harness::{Daemon, Harness, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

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
fn the_newest_claim_on_a_host_survives_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    // Created last, yet listed first in the bucket.
    create_app(&first, "z-old", &["shared.test"]);
    create_app(&first, "a-new", &["shared.test"]);
    let (old, new) = (
        stage(&first, greeter("from z-old")),
        stage(&first, greeter("from a-new")),
    );
    commit(&first, "z-old", &old);
    let version = commit(&first, "a-new", &new);
    assert_eq!(
        first.ingress("shared.test", "/"),
        (200, "from a-new".to_string())
    );
    first.stop();

    let second = harness.daemon(&bucket);
    let (_, app) = second.request("GET", "/apps/a-new", None);
    assert_eq!(app["version"], version.as_str());
    let served = wait_until("the restored Apps to serve", NODE_TIMEOUT, || {
        let (status, body) = second.ingress("shared.test", "/");
        (status == 200).then_some(body)
    });
    assert_eq!(served, "from a-new");
    // Every healthy Node of a-new answers, never z-old's.
    for _ in 0..4 {
        assert_eq!(
            second.ingress("shared.test", "/"),
            (200, "from a-new".to_string())
        );
    }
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

/// A Worker that answers with what the Co-hosted Worker `script` answers
/// over its `HELPER` service binding, which `cohosted` stages it as.
fn binder(script: &str, cohosted: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { async fetch(request, env) { const reply = await env.HELPER.fetch(request); return new Response(`helper says ${await reply.text()}`); } };",
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [{ "binding": "HELPER", "service": script }],
        },
        "cohosted": { script: cohosted },
    })
}

#[test]
fn co_hosted_workers_commit_with_their_primary_worker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop", &["shop.test"]);

    let helper = stage(&daemon, greeter("hello v1"));
    let primary = stage(&daemon, binder("helper", &helper));
    let version = commit(&daemon, "shop", &primary);
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "helper says hello v1".to_string())
    );
    // Each Worker is deployed under its own script name in the App's Prefix.
    let keys = bucket.keys("shop/deploy");
    for pointer in [
        "shop/deploy/helper/current.json",
        "shop/deploy/shop/current.json",
    ] {
        assert!(keys.iter().any(|key| key == pointer), "{pointer}: {keys:?}");
    }

    // A new Co-hosted Worker is a new Primary Worker Artifact, whose Commit
    // serves it even though the Primary Worker's own code is unchanged.
    let helper = stage(&daemon, greeter("hello v2"));
    let primary = stage(&daemon, binder("helper", &helper));
    assert_eq!(commit(&daemon, "shop", &primary), version);
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "helper says hello v2".to_string())
    );

    // A service binding needs its Co-hosted Worker in the Artifact.
    let mut unbacked = binder("helper", &helper);
    unbacked["cohosted"] = json!({});
    let (status, body) = daemon.request("POST", "/artifacts", Some(unbacked));
    assert_eq!(status, 400, "{body}");

    // A Co-hosted Worker that isn't staged, or that takes the App's own
    // script name, fails the Commit without changing what the App serves.
    for (script, cohosted, expected) in [
        ("helper", "0".repeat(64), 404),
        ("shop", helper.clone(), 400),
    ] {
        let artifact = stage(&daemon, binder(script, &cohosted));
        let (status, body) = daemon.request(
            "POST",
            "/apps/shop/commit",
            Some(json!({ "artifact": artifact })),
        );
        assert_eq!(status, expected, "{script}: {body}");
    }
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "helper says hello v2".to_string())
    );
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
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(self.0 as libc::pid_t, libc::SIGCONT);
        }
    }
}

#[test]
fn ingress_takes_turns_across_healthy_nodes_only() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let (status, app) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "pair", "hosts": ["pair.test"], "nodes": 2 })),
    );
    assert_eq!(status, 201, "{app}");
    let nodes = app["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2, "{app}");
    assert_eq!(nodes[0]["id"], "pair.0");
    assert_eq!(nodes[1]["id"], "pair.1");
    assert_ne!(nodes[0]["publicPort"], nodes[1]["publicPort"]);
    assert!(daemon.data_dir.join("apps/pair/nodes/0").is_dir());
    assert!(daemon.data_dir.join("apps/pair/nodes/1").is_dir());

    let artifact = stage(&daemon, identifier());
    commit(&daemon, "pair", &artifact);

    let served: Vec<String> = (0..6)
        .map(|_| {
            let (status, body) = daemon.ingress("pair.test", "/");
            assert_eq!(status, 200, "{body}");
            body
        })
        .collect();
    for turn in 0..4 {
        assert_ne!(served[turn], served[turn + 1], "{served:?}");
        assert_eq!(served[turn], served[turn + 2], "{served:?}");
    }

    // A Node that stops answering celld's health endpoint gets no traffic.
    let frozen = app["nodes"][0]["pid"].as_u64().unwrap() as u32;
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(frozen as libc::pid_t, libc::SIGSTOP);
    }
    let _resume = Resume(frozen);
    wait_until("Node 0 to turn unhealthy", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/pair", None);
        (app["nodes"][0]["healthy"] == false && app["nodes"][1]["healthy"] == true).then_some(())
    });
    let remaining: Vec<String> = (0..4)
        .map(|_| {
            let (status, body) = daemon.ingress("pair.test", "/");
            assert_eq!(status, 200, "{body}");
            body
        })
        .collect();
    assert!(
        remaining.iter().all(|id| id == &remaining[0]),
        "{remaining:?}"
    );
    assert!(served.contains(&remaining[0]), "{remaining:?} {served:?}");
}

#[test]
fn deleting_an_app_waits_for_its_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "race", &["race.test"]);
    let artifact = stage(&daemon, greeter("racing"));

    let (committed, deleted) = std::thread::scope(|scope| {
        let committing = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/race/commit",
                Some(json!({ "artifact": artifact })),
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
    let (status, _) = daemon.ingress("race.test", "/");
    assert_eq!(status, 404);
}
