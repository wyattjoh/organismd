//! The State service keeps Alchemy stack state in the bucket, and the Stack
//! lease lets one deploy of a stack and stage write it at a time.

mod harness;

use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness, wait_until};
use serde_json::{Value, json};

const LEASE: &str = "Organism-Stack-Lease";
const TOKEN: &str = "a-test-token-that-is-long-enough";
const STAGE: &str = "/state/stacks/shop/stages/dev";
/// Long enough that a loaded test host still asks for the lease again well
/// before it runs out.
const SHORT_TTL: Duration = Duration::from_secs(3);

/// Takes the Stack lease of `shop`/`stage` for `holder`, returning its token.
fn acquire(daemon: &Daemon, stage: &str, holder: &str, ttl_seconds: u64) -> String {
    let (status, body) = daemon.request(
        "POST",
        &format!("/state/stacks/shop/stages/{stage}/lease"),
        Some(json!({ "holder": holder, "ttlSeconds": ttl_seconds })),
    );
    assert_eq!(status, 201, "acquire: {body}\n{}", daemon.logs());
    assert_eq!(body["holder"], holder);
    assert_eq!(body["ttlSeconds"], ttl_seconds);
    body["token"].as_str().unwrap().to_string()
}

fn with_lease(
    daemon: &Daemon,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (u16, Value) {
    daemon.request_with(method, path, &[(LEASE, token)], body)
}

fn sorted(value: Value) -> Vec<String> {
    let mut names: Vec<String> = serde_json::from_value(value).unwrap();
    names.sort();
    names
}

#[test]
fn every_state_operation_round_trips_through_the_bucket() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let token = acquire(&daemon, "dev", "laptop", 60);

    // Nothing is there yet, and absence reads as null rather than a 404.
    let (status, body) = daemon.request("GET", "/state/stacks", None);
    assert_eq!((status, body), (200, json!([])));
    let (status, body) = daemon.request("GET", &format!("{STAGE}/resources/app%2FWorker"), None);
    assert_eq!((status, body), (200, Value::Null));
    let (status, body) = daemon.request("GET", &format!("{STAGE}/output"), None);
    assert_eq!((status, body), (200, Value::Null));

    // An FQN with a `/` in it is one resource.
    let worker = json!({ "status": "created", "logicalId": "Worker", "attr": { "url": "x" } });
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/app%2FWorker"),
        &token,
        Some(worker.clone()),
    );
    assert_eq!((status, &body), (200, &worker), "{}", daemon.logs());
    let old = json!({ "status": "replaced", "logicalId": "Db" });
    let (status, _) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/Db"),
        &token,
        Some(old.clone()),
    );
    assert_eq!(status, 200);
    // Overwriting an existing resource is a conditional update.
    let worker = json!({ "status": "updated", "logicalId": "Worker" });
    let (status, _) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/app%2FWorker"),
        &token,
        Some(worker.clone()),
    );
    assert_eq!(status, 200);
    let output = json!({ "url": "https://shop.test" });
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/output"),
        &token,
        Some(output.clone()),
    );
    assert_eq!((status, &body), (200, &output));
    let prod = acquire(&daemon, "prod", "ci", 60);
    let (status, _) = with_lease(
        &daemon,
        "PUT",
        "/state/stacks/shop/stages/prod/resources/Db",
        &prod,
        Some(old.clone()),
    );
    assert_eq!(status, 200);

    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources/app%2FWorker"), None);
    assert_eq!(body, worker);
    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources"), None);
    assert_eq!(sorted(body), ["Db", "app/Worker"]);
    let (_, body) = daemon.request("GET", &format!("{STAGE}/replaced-resources"), None);
    assert_eq!(body, json!([old]));
    let (_, body) = daemon.request("GET", &format!("{STAGE}/output"), None);
    assert_eq!(body, output);
    let (_, body) = daemon.request("GET", "/state/stacks", None);
    assert_eq!(body, json!(["shop"]));
    let (_, body) = daemon.request("GET", "/state/stacks/shop/stages", None);
    assert_eq!(sorted(body), ["dev", "prod"]);
    let keys = bucket.keys("_organism/state");
    assert!(
        keys.contains(&"_organism/state/shop/dev/output.json".to_string()),
        "{keys:?}"
    );

    // The state lives in the bucket, so a restarted daemon still has it.
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources/app%2FWorker"), None);
    assert_eq!(body, worker);

    let (status, body) = with_lease(
        &daemon,
        "DELETE",
        &format!("{STAGE}/resources/Db"),
        &token,
        None,
    );
    assert_eq!(status, 204, "{body}");
    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources/Db"), None);
    assert_eq!(body, Value::Null);
    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources"), None);
    assert_eq!(body, json!(["app/Worker"]));

    // Deleting one stage leaves the others.
    let (status, body) = with_lease(
        &daemon,
        "DELETE",
        "/state/stacks/shop?stage=dev",
        &token,
        None,
    );
    assert_eq!(status, 204, "{body}");
    let (_, body) = daemon.request("GET", &format!("{STAGE}/resources"), None);
    assert_eq!(body, json!([]));
    let (_, body) = daemon.request("GET", &format!("{STAGE}/output"), None);
    assert_eq!(body, Value::Null);
    let (_, body) = daemon.request("GET", "/state/stacks/shop/stages", None);
    assert_eq!(body, json!(["prod"]));

    // Deleting the whole stack needs a live lease on one of its stages, and
    // no other holder on any of them.
    let (status, body) = daemon.request("DELETE", "/state/stacks/shop", None);
    assert_eq!(status, 409, "{body}");
    let (status, body) = with_lease(&daemon, "DELETE", "/state/stacks/shop", "not-a-lease", None);
    assert_eq!(status, 409, "{body}");
    let (status, body) = with_lease(&daemon, "DELETE", "/state/stacks/shop", &token, None);
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("by ci"), "{body}");
    let (status, body) = with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &token, None);
    assert_eq!(status, 204, "{body}");
    let (status, body) = with_lease(&daemon, "DELETE", "/state/stacks/shop", &prod, None);
    assert_eq!(status, 204, "{body}");
    let (_, body) = daemon.request("GET", "/state/stacks", None);
    assert_eq!(body, json!([]));
    // Retained shadows and roots fence delayed requests; only logical State
    // disappears from the HTTP contract.
    assert!(!bucket.keys("_organism/state").is_empty());
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/resources/app%2FWorker"), None)
            .1,
        Value::Null
    );
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!([])
    );
}

#[test]
fn state_writes_need_the_stack_lease() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let resource = format!("{STAGE}/resources/Worker");
    let value = json!({ "status": "created" });

    let (status, body) = daemon.request("PUT", &resource, Some(value.clone()));
    assert_eq!(status, 409, "{body}");
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &resource,
        "not-a-lease",
        Some(value.clone()),
    );
    assert_eq!(status, 409, "{body}");

    let token = acquire(&daemon, "dev", "laptop", 60);
    let (status, body) = daemon.request("PUT", &resource, Some(value.clone()));
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no Stack lease token"),
        "{body}"
    );
    for (method, path) in [("PUT", &format!("{STAGE}/output")), ("DELETE", &resource)] {
        let (status, body) = with_lease(&daemon, method, path, "not-a-lease", Some(value.clone()));
        assert_eq!(status, 409, "{method} {path}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("by laptop"),
            "{body}"
        );
    }
    let (status, _) = with_lease(
        &daemon,
        "DELETE",
        "/state/stacks/shop?stage=dev",
        "not-a-lease",
        None,
    );
    assert_eq!(status, 409);
    assert!(bucket.keys("_organism/state").is_empty());

    // A lease for one stage doesn't cover another.
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        "/state/stacks/shop/stages/prod/resources/Worker",
        &token,
        Some(value),
    );
    assert_eq!(status, 409, "{body}");
}

#[test]
fn a_second_deploy_is_refused_while_the_lease_is_held() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let lease = format!("{STAGE}/lease");
    let (status, taken) = daemon.request("POST", &lease, Some(json!({ "holder": "laptop" })));
    assert_eq!(status, 201, "{taken}");
    let first = taken["token"].as_str().unwrap().to_string();

    let (status, body) = daemon.request("POST", &lease, Some(json!({ "holder": "ci" })));
    assert_eq!(status, 409, "{body}");
    let message = body["error"].as_str().unwrap();
    assert!(
        message.contains("stack shop stage dev is being deployed by laptop"),
        "{message}"
    );

    // Renewing pushes the expiry out; only the holder can.
    thread::sleep(Duration::from_millis(50));
    let (status, renewed) = with_lease(&daemon, "PUT", &lease, &first, None);
    assert_eq!(status, 200, "{renewed}");
    assert_eq!(renewed["token"], first.as_str());
    assert!(
        renewed["expiresAt"].as_u64() > taken["expiresAt"].as_u64(),
        "{renewed} {taken}"
    );
    let (status, body) = with_lease(&daemon, "PUT", &lease, "not-a-lease", None);
    assert_eq!(status, 409, "{body}");
    let (status, body) = with_lease(&daemon, "DELETE", &lease, "not-a-lease", None);
    assert_eq!(status, 409, "{body}");

    // Released, it is free at once, and the old holder's token is spent.
    let (status, body) = with_lease(&daemon, "DELETE", &lease, &first, None);
    assert_eq!(status, 204, "{body}");
    let second = acquire(&daemon, "dev", "ci", 60);
    assert_ne!(first, second);
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/Worker"),
        &first,
        Some(json!({})),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("by ci"), "{body}");
    let (status, _) = with_lease(&daemon, "PUT", &lease, &first, None);
    assert_eq!(status, 409);
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/Worker"),
        &second,
        Some(json!({})),
    );
    assert_eq!(status, 200, "{body}");

    // Another stage of the same stack has a lease of its own.
    acquire(&daemon, "prod", "laptop", 60);
}

#[test]
fn an_expired_lease_can_be_taken_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let lease = format!("{STAGE}/lease");
    let crashed = acquire(&daemon, "dev", "crashed deploy", SHORT_TTL.as_secs());

    let (status, body) = daemon.request("POST", &lease, None);
    assert_eq!(status, 409, "{body}");
    thread::sleep(SHORT_TTL + Duration::from_millis(500));

    // Nobody renewed it, so it ran out on its own.
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/Worker"),
        &crashed,
        Some(json!({})),
    );
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("expired"),
        "{body}"
    );
    let (status, body) = with_lease(&daemon, "PUT", &lease, &crashed, None);
    assert_eq!(status, 409, "{body}");

    let (status, body) = daemon.request("POST", &lease, None);
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["ttlSeconds"], 60);
    let token = body["token"].as_str().unwrap();
    let (status, body) = with_lease(
        &daemon,
        "PUT",
        &format!("{STAGE}/resources/Worker"),
        token,
        Some(json!({})),
    );
    assert_eq!(status, 200, "{body}");
}

#[test]
fn lease_ttls_are_bounded() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for ttl in [0, 3601] {
        let (status, body) = daemon.request(
            "POST",
            &format!("{STAGE}/lease"),
            Some(json!({ "ttlSeconds": ttl })),
        );
        assert_eq!(status, 400, "{ttl}: {body}");
    }
}

#[test]
fn lease_holders_are_short_and_printable() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let lease = format!("{STAGE}/lease");
    // The limit counts bytes, not characters.
    for holder in ["h".repeat(257), "\u{e9}".repeat(129)] {
        let (status, body) = daemon.request("POST", &lease, Some(json!({ "holder": holder })));
        assert_eq!(status, 400, "{body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("holder: must be at most 256 bytes"));
        assert!(!message.contains(&holder));
    }
    for control in ["\u{1b}", "\n", "\r", "\0", "\u{7f}", "\u{9b}"] {
        let holder = format!("ci{control}[2J");
        let (status, body) = daemon.request("POST", &lease, Some(json!({ "holder": holder })));
        assert_eq!(status, 400, "{control:?}: {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("control characters"), "{message}");
        assert!(!message.contains(control), "{message}");
    }
    // A refused holder takes nothing, so the stage is still free.
    acquire(&daemon, "dev", &"\u{e9}".repeat(128), 60);
    acquire(&daemon, "prod", "dev@laptop (pid 1)", 60);
}

/// `levels` arrays nested in each other.
fn nested(levels: usize) -> Value {
    (1..levels).fold(json!([]), |inner, _| json!([inner]))
}

#[test]
fn a_value_nested_too_deep_is_refused_and_leaves_its_stage_readable() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let token = acquire(&daemon, "dev", "laptop", 60);
    let resource = format!("{STAGE}/resources/Deep");
    let output = format!("{STAGE}/output");
    for path in [&resource, &output] {
        // 125 levels still parse as a request, but not inside a snapshot.
        for levels in [65, 125] {
            let (status, body) = with_lease(&daemon, "PUT", path, &token, Some(nested(levels)));
            assert_eq!(status, 400, "{path} {levels}: {body}");
            let message = body["error"].as_str().unwrap();
            assert!(message.contains("64 levels"), "{message}");
        }
        assert_eq!(daemon.request("GET", path, None), (200, Value::Null));
        let deepest = nested(64);
        assert_eq!(
            with_lease(&daemon, "PUT", path, &token, Some(deepest.clone())),
            (200, deepest)
        );
    }
    for _ in 0..2 {
        for path in [&resource, &output] {
            assert_eq!(daemon.request("GET", path, None), (200, nested(64)));
        }
        assert_eq!(
            daemon.request("GET", "/state/stacks", None),
            (200, json!(["shop"]))
        );
        daemon.stop();
        daemon = harness.daemon(&bucket);
    }
    let (status, _) = with_lease(&daemon, "DELETE", &resource, &token, None);
    assert_eq!(status, 204);
}

#[test]
fn a_stage_whose_snapshot_no_longer_parses_can_be_deleted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let token = acquire(&daemon, "dev", "laptop", 60);
    let resource = format!("{STAGE}/resources/Worker");
    let value = json!({ "status": "created" });
    let (status, _) = with_lease(&daemon, "PUT", &resource, &token, Some(value.clone()));
    assert_eq!(status, 200);
    // As an older organismd committed a value nested too deep to read back.
    let row = json!({ "deleted": false, "value": nested(125) });
    let snapshot = json!({ "values": { "resources/Worker.json": row }, "cleared": false });
    for key in bucket.keys("_organism/state-journal/shop/dev") {
        bucket.put(&key, &snapshot.to_string());
    }
    assert_eq!(daemon.request("GET", "/state/stacks", None).0, 500);

    let (status, body) = with_lease(
        &daemon,
        "DELETE",
        "/state/stacks/shop?stage=dev",
        &token,
        None,
    );
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        daemon.request("GET", "/state/stacks", None),
        (200, json!([]))
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, Value::Null));
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &token, Some(value.clone())),
        (200, value)
    );
}

#[test]
fn the_tcp_api_serves_state_behind_the_bearer_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );

    let (status, _) = daemon.remote_request("GET", "/state/stacks", None, None);
    assert_eq!(status, 401);
    let (status, _) = daemon.remote_request("POST", &format!("{STAGE}/lease"), None, None);
    assert_eq!(status, 401);
    let (status, body) = daemon.remote_request("GET", "/state/stacks", Some(TOKEN), None);
    assert_eq!((status, body), (200, json!([])));
    // Alchemy's getVersion: the state store contract organismd implements.
    let (status, _) = daemon.remote_request("GET", "/version", None, None);
    assert_eq!(status, 401);
    let (status, body) = daemon.remote_request("GET", "/version", Some(TOKEN), None);
    assert_eq!((status, body), (200, json!({ "version": 5 })));
    let (status, body) =
        daemon.remote_request("POST", &format!("{STAGE}/lease"), Some(TOKEN), None);
    assert_eq!(status, 201, "{body}");
}

#[test]
fn a_slow_write_neither_holds_up_a_rival_nor_outlives_its_lease() {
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
    let ttl = Duration::from_secs(6);
    let token = acquire(&daemon, "dev", "laptop", ttl.as_secs());

    // Hold the already-sent State request, but leave the durable lease-root
    // fence available so expiry can be recorded before the 409 response.
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state/shop/dev/resources/Worker.json",
        bucket.name
    ));
    let started = Instant::now();
    let write = thread::scope(|scope| {
        let write = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &format!("{STAGE}/resources/Worker"),
                &token,
                Some(json!({})),
            )
        });
        wait_until("held resource write", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        // A rival is refused at once rather than waiting on that write.
        let asked = Instant::now();
        let (status, body) = daemon.request(
            "POST",
            &format!("{STAGE}/lease"),
            Some(json!({ "holder": "ci" })),
        );
        assert_eq!(status, 409, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("by laptop"),
            "{body}"
        );
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "{:?}",
            asked.elapsed()
        );
        write.join().unwrap()
    });
    proxy.release_held();

    // The write is abandoned once the lease runs out under it.
    let (status, body) = write;
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("ran out before the write landed"),
        "{body}"
    );
    assert!(
        started.elapsed() < ttl + Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn parallel_writes_to_a_stage_never_redo_each_others_snapshots() {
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
    let token = acquire(&daemon, "dev", "laptop", 600);
    // As slow as a remote bucket, so that the writes overlap.
    proxy.response_delay(Duration::from_millis(10));
    let ready = Barrier::new(16);
    thread::scope(|scope| {
        for index in 0..16 {
            let (daemon, token, ready) = (&daemon, &token, &ready);
            scope.spawn(move || {
                ready.wait();
                let (status, body) = with_lease(
                    daemon,
                    "PUT",
                    &format!("{STAGE}/resources/R{index:02}"),
                    token,
                    Some(json!({ "write": index })),
                );
                assert_eq!(status, 200, "write {index}: {body}");
            });
        }
    });
    let snapshots = bucket.keys("_organism/state-journal/shop/dev/").len();

    let resources = daemon.request("GET", &format!("{STAGE}/resources"), None).1;
    let written: Vec<String> = (0..16).map(|index| format!("R{index:02}")).collect();
    assert_eq!(sorted(resources), written);
    for (index, name) in written.iter().enumerate() {
        assert_eq!(
            daemon.request("GET", &format!("{STAGE}/resources/{name}"), None),
            (200, json!({ "write": index }))
        );
    }
    assert_eq!(snapshots, 16, "one snapshot for each write");
}

#[test]
fn a_late_resource_delete_cannot_erase_a_successor_even_after_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let resource = format!("{STAGE}/resources/Worker");
    let key = "_organism/state/shop/dev/resources/Worker.json";
    let first = acquire(&daemon, "dev", "first", 60);
    assert_eq!(
        with_lease(
            &daemon,
            "PUT",
            &resource,
            &first,
            Some(json!({"version": 1}))
        )
        .0,
        200
    );
    // Deletion is now a conditional PUT of a tombstone, not an S3 DELETE.
    proxy.hold_first_matching(&format!("PUT /{}/{key}", bucket.name));
    thread::scope(|scope| {
        let deleting = scope.spawn(|| with_lease(&daemon, "DELETE", &resource, &first, None));
        wait_until("held resource tombstone", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        let (status, body) = deleting.join().unwrap();
        assert_eq!(status, 409, "{body}");
    });
    let next = acquire(&daemon, "dev", "successor", 60);
    let current = json!({"version": 2});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &next, Some(current.clone())).0,
        200
    );
    // The abandoned request is not protected by the daemon's memory or its
    // cancelled future: it can still arrive after a clean daemon restart.
    daemon.stop();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    proxy.forward_held();
    wait_until(
        "late tombstone answered by storage",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, current));
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Worker"])
    );
}

// A conditional shadow write may land after refusal; only a committed root
// in the durable Stack lease record can make it visible.
#[test]
fn held_delete_before_successor_write_never_becomes_visible() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let resource = format!("{STAGE}/resources/Worker");
    let first = acquire(&daemon, "dev", "first", 60);
    let original = json!({"status": "created"});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(original.clone())).0,
        200
    );
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state/shop/dev/resources/Worker.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let deleting = scope.spawn(|| with_lease(&daemon, "DELETE", &resource, &first, None));
        wait_until("held state deletion", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert_eq!(deleting.join().unwrap().0, 409);
    });
    daemon.stop();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    proxy.forward_held();
    wait_until("late deletion answered", Duration::from_secs(10), || {
        (proxy.forwarded_answers() > 0).then_some(())
    });
    assert_eq!(
        daemon.request("GET", &resource, None),
        (200, original.clone())
    );
    let _successor = acquire(&daemon, "dev", "successor", 60);
    assert_eq!(daemon.request("GET", &resource, None), (200, original));
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Worker"])
    );
}

#[test]
fn a_delayed_commit_cannot_change_accepted_state_after_release() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let resource = format!("{STAGE}/resources/Worker");
    let original = json!({"status": "created"});
    let first = acquire(&daemon, "dev", "first", 60);
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(original.clone())).0,
        200
    );
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/dev.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &resource,
                &first,
                Some(json!({"stale": true})),
            )
        });
        wait_until("held State commit", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        // Neither renewal nor release may wait for a blocked State CAS.
        let start = Instant::now();
        assert_eq!(
            with_lease(&daemon, "PUT", &format!("{STAGE}/lease"), &first, None).0,
            200
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    daemon.stop();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let _next = acquire(&daemon, "dev", "successor", 60);
    proxy.forward_held();
    wait_until(
        "abandoned State root CAS answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, original));
}

#[test]
fn renewal_and_release_never_wait_for_commits_taking_turns() {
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
    let first = acquire(&daemon, "dev", "first", 60);
    let lease = format!("{STAGE}/lease");
    let blocked = format!("{STAGE}/resources/Blocked");
    let waiting = format!("{STAGE}/resources/Waiting");
    let value = json!({"status": "created"});
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/dev.json",
        bucket.name
    ));
    let write = |path| with_lease(&daemon, "PUT", path, &first, Some(value.clone()));
    thread::scope(|scope| {
        let held = scope.spawn(|| write(&blocked));
        wait_until("held State commit", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        let queued = scope.spawn(|| write(&waiting));
        // Its shadow is the last thing a write stores before its commit.
        wait_until("second write's shadow", Duration::from_secs(10), || {
            bucket.get("_organism/state/shop/dev/resources/Waiting.json")
        });
        let started = Instant::now();
        assert_eq!(with_lease(&daemon, "PUT", &lease, &first, None).0, 200);
        assert_eq!(with_lease(&daemon, "DELETE", &lease, &first, None).0, 204);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(held.join().unwrap().0, 409);
        assert_eq!(queued.join().unwrap().0, 409);
    });
    // The abandoned commit gives its turn up at once, though its request
    // still hangs.
    let next = acquire(&daemon, "dev", "next", 60);
    let started = Instant::now();
    assert_eq!(
        with_lease(&daemon, "PUT", &waiting, &next, Some(value.clone())).0,
        200
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Waiting"])
    );
    proxy.release_held();
}

#[test]
fn an_expired_leases_delayed_commit_cannot_become_visible() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let resource = format!("{STAGE}/resources/Worker");
    let first = acquire(&daemon, "dev", "first", 7);
    let original = json!({"version": 1});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(original.clone())).0,
        200
    );
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/dev.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &resource,
                &first,
                Some(json!({"stale": true})),
            )
        });
        wait_until(
            "held expiring State commit",
            Duration::from_secs(10),
            || proxy.holding().then_some(()),
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    assert_eq!(
        daemon.request("GET", &resource, None),
        (200, original.clone())
    );
    daemon.stop();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let _next = acquire(&daemon, "dev", "second", 60);
    proxy.forward_held();
    wait_until(
        "expired State CAS answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, original));
}

#[test]
fn a_failed_state_commit_does_not_expose_its_prepared_value() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let resource = format!("{STAGE}/resources/Worker");
    let first = acquire(&daemon, "dev", "first", 60);
    let original = json!({"version": 1});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(original.clone())).0,
        200
    );
    proxy.refuse_matching(Some(&format!(
        "PUT /{}/_organism/stack-leases/shop/dev.json",
        bucket.name
    )));
    assert_eq!(
        with_lease(
            &daemon,
            "PUT",
            &resource,
            &first,
            Some(json!({"version": 2}))
        )
        .0,
        500
    );
    assert_eq!(
        daemon.request("GET", &resource, None),
        (200, original.clone())
    );
    daemon.stop();
    proxy.refuse_matching(None);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, original));
    let current = json!({"version": 3});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(current.clone())).0,
        200
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, current));
}

#[test]
fn legacy_values_resembling_state_envelopes_round_trip() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let token = acquire(&daemon, "dev", "first", 60);
    for (index, value) in [
        json!({"_organismStateV1": {"nonce": "legacy", "value": {"real": true}, "deleted": true}}),
        json!({"_organismStateV1": "not an internal record"}),
    ]
    .into_iter()
    .enumerate()
    {
        let path = format!("{STAGE}/resources/Worker{index}");
        let key = format!("_organism/state/shop/dev/resources/Worker{index}.json");
        bucket.put(&key, &value.to_string());
        assert_eq!(daemon.request("GET", &path, None), (200, value.clone()));
        assert_eq!(
            with_lease(&daemon, "PUT", &path, &token, Some(value.clone())).0,
            200
        );
        assert_eq!(daemon.request("GET", &path, None), (200, value.clone()));
        daemon.stop();
        daemon = harness.daemon(&bucket);
        assert_eq!(daemon.request("GET", &path, None), (200, value));
    }
    let path = format!("{STAGE}/resources/Worker1");
    assert_eq!(
        with_lease(&daemon, "PUT", &path, &token, Some(Value::Null)).0,
        200
    );
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    assert_eq!(daemon.request("GET", &path, None), (200, Value::Null));
    assert_eq!(
        sorted(daemon.request("GET", &format!("{STAGE}/resources"), None).1),
        ["Worker0", "Worker1"]
    );
}

#[test]
fn abandoned_first_shadow_does_not_force_legacy_listing_after_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let token = acquire(&daemon, "dev", "first", 60);
    let stale = format!("{STAGE}/resources/Stale");
    let accepted = format!("{STAGE}/resources/Accepted");
    let value = json!({"status": "replaced", "source": "accepted"});
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state-journal/shop/dev/",
        bucket.name
    ));
    thread::scope(|scope| {
        let pending = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &stale,
                &token,
                Some(json!({"status": "replaced", "source": "stale"})),
            )
        });
        wait_until("held first snapshot", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "PUT", &accepted, &token, Some(value.clone())).0,
            200
        );
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &token, None).0,
            204
        );
        assert_eq!(pending.join().unwrap().0, 409);
    });
    daemon.stop();
    daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    proxy.forward_held();
    wait_until("late snapshot answered", Duration::from_secs(10), || {
        (proxy.forwarded_answers() > 0).then_some(())
    });
    // The first read on a restarted daemon also loads the Stack lease.
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Accepted"])
    );
    for (path, expected) in [
        (format!("{STAGE}/resources"), json!(["Accepted"])),
        (format!("{STAGE}/replaced-resources"), json!([value])),
    ] {
        let before = proxy.requests();
        assert_eq!(daemon.request("GET", &path, None), (200, expected));
        assert_eq!(
            proxy.requests() - before,
            1,
            "{path} must use only the accepted snapshot"
        );
    }
    assert_eq!(daemon.request("GET", &stale, None).1, Value::Null);
    let next = acquire(&daemon, "dev", "successor", 60);
    assert_eq!(
        with_lease(
            &daemon,
            "DELETE",
            "/state/stacks/shop?stage=dev",
            &next,
            None
        )
        .0,
        204
    );
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([])
    );
}

#[test]
fn listing_keeps_untouched_raw_state_and_fences_deleted_generations() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let token = acquire(&daemon, "dev", "first", 60);
    let legacy = json!({"status": "replaced", "source": "raw"});
    bucket.put(
        "_organism/state/shop/dev/resources/Legacy.json",
        &legacy.to_string(),
    );
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Legacy"])
    );
    let current = json!({"status": "replaced", "source": "snapshot"});
    assert_eq!(
        with_lease(
            &daemon,
            "PUT",
            &format!("{STAGE}/resources/New"),
            &token,
            Some(current.clone())
        )
        .0,
        200
    );
    for _ in 0..2 {
        assert_eq!(
            daemon.request("GET", &format!("{STAGE}/resources"), None).1,
            json!(["Legacy", "New"])
        );
        assert_eq!(
            daemon
                .request("GET", &format!("{STAGE}/replaced-resources"), None)
                .1,
            json!([legacy, current])
        );
        daemon.stop();
        daemon = harness.daemon(&bucket);
    }
    assert_eq!(
        with_lease(
            &daemon,
            "DELETE",
            &format!("{STAGE}/resources/Legacy"),
            &token,
            None
        )
        .0,
        204
    );
    assert_eq!(
        with_lease(
            &daemon,
            "DELETE",
            "/state/stacks/shop?stage=dev",
            &token,
            None
        )
        .0,
        204
    );
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!([])
    );
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([])
    );
    let next = json!({"status": "replaced", "source": "recreated"});
    assert_eq!(
        with_lease(
            &daemon,
            "PUT",
            &format!("{STAGE}/resources/New"),
            &token,
            Some(next.clone())
        )
        .0,
        200
    );
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["New"])
    );
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([next])
    );
}

#[test]
fn late_writes_cannot_resurrect_a_recreated_resource_or_replace_output() {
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
    let resource = format!("{STAGE}/resources/Worker");
    let output = format!("{STAGE}/output");
    let first = acquire(&daemon, "dev", "first", 60);
    let same = json!({"status": "replaced", "value": 1});
    let current = json!({"status": "created", "value": 2});
    let key = "_organism/state/shop/dev/resources/Worker.json";
    // Legacy raw State is readable, and its first update uses its ETag.
    bucket.put(key, &same.to_string());
    assert_eq!(daemon.request("GET", &resource, None).1, same);
    proxy.hold_first_matching(&format!("PUT /{}/{key}", bucket.name));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &resource,
                &first,
                Some(json!({"stale": true})),
            )
        });
        wait_until("held old write", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    let second = acquire(&daemon, "dev", "successor", 60);
    assert_eq!(
        with_lease(&daemon, "DELETE", &resource, &second, None).0,
        204
    );
    assert_eq!(daemon.request("GET", &resource, None).1, Value::Null);
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!([])
    );
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([])
    );
    assert_eq!(daemon.request("GET", "/state/stacks", None).1, json!([]));
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!([])
    );
    assert!(
        bucket.get(key).is_some(),
        "the tombstone must remain durable"
    );
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &second, Some(same.clone())).0,
        200
    );
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &second, Some(current.clone())).0,
        200
    );
    proxy.forward_held();
    wait_until(
        "late resource write answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None).1, current);
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([])
    );

    let original = json!({"old": true});
    let replacement = json!({"new": true});
    assert_eq!(
        with_lease(&daemon, "PUT", &output, &second, Some(original.clone())).0,
        200
    );
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state/shop/dev/output.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &output,
                &second,
                Some(json!({"stale": true})),
            )
        });
        wait_until("held output write", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &second, None).0,
            204
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    let third = acquire(&daemon, "dev", "third", 60);
    proxy.forward_held();
    wait_until(
        "late output write answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 1).then_some(()),
    );
    assert_eq!(daemon.request("GET", &output, None), (200, original));
    assert_eq!(
        with_lease(&daemon, "PUT", &output, &third, Some(replacement.clone())).0,
        200
    );
    assert_eq!(daemon.request("GET", &output, None), (200, replacement));
}

#[test]
fn repeated_payloads_have_distinct_generations_across_lease_handoff() {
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
    let resource = format!("{STAGE}/resources/Worker");
    let key = "_organism/state/shop/dev/resources/Worker.json";
    let same = json!({"status": "created"});
    let first = acquire(&daemon, "dev", "first", 60);
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(same.clone())).0,
        200
    );
    let initial = bucket.get(key).unwrap();
    proxy.hold_first_matching(&format!("PUT /{}/{key}", bucket.name));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &resource,
                &first,
                Some(json!({"stale": true})),
            )
        });
        wait_until("held conditional update", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    let second = acquire(&daemon, "dev", "second", 60);
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &second, Some(same.clone())).0,
        200
    );
    assert_ne!(
        bucket.get(key).unwrap(),
        initial,
        "identical JSON must change its stored generation"
    );
    proxy.forward_held();
    wait_until(
        "late repeated-payload update answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, same));
}

#[test]
fn deletion_of_an_absent_resource_fences_an_abandoned_create() {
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
    let resource = format!("{STAGE}/resources/New");
    let first = acquire(&daemon, "dev", "first", 60);
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state/shop/dev/resources/New.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let stale = scope.spawn(|| {
            with_lease(
                &daemon,
                "PUT",
                &resource,
                &first,
                Some(json!({"stale": true})),
            )
        });
        wait_until("held conditional create", Duration::from_secs(10), || {
            proxy.holding().then_some(())
        });
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert_eq!(stale.join().unwrap().0, 409);
    });
    let second = acquire(&daemon, "dev", "second", 60);
    assert_eq!(
        with_lease(&daemon, "DELETE", &resource, &second, None).0,
        204
    );
    assert_eq!(daemon.request("GET", &resource, None).1, Value::Null);
    let current = json!({"current": true});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &second, Some(current.clone())).0,
        200
    );
    proxy.forward_held();
    wait_until(
        "late conditional create answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, current));
}

#[test]
fn a_late_stage_delete_cannot_erase_a_successor_after_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let first = acquire(&daemon, "dev", "first", 60);
    let resource = format!("{STAGE}/resources/Worker");
    let output = format!("{STAGE}/output");
    let old = json!({"status": "replaced", "version": 1});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &first, Some(old)).0,
        200
    );
    assert_eq!(
        with_lease(&daemon, "PUT", &output, &first, Some(json!({"old": true}))).0,
        200
    );

    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/dev.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let deleting = scope.spawn(|| {
            with_lease(
                &daemon,
                "DELETE",
                "/state/stacks/shop?stage=dev",
                &first,
                None,
            )
        });
        wait_until(
            "held stage tombstone commit",
            Duration::from_secs(10),
            || proxy.holding().then_some(()),
        );
        let start = Instant::now();
        assert_eq!(
            with_lease(&daemon, "PUT", &format!("{STAGE}/lease"), &first, None).0,
            200
        );
        assert_eq!(
            with_lease(&daemon, "DELETE", &format!("{STAGE}/lease"), &first, None).0,
            204
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        let (status, body) = deleting.join().unwrap();
        assert_eq!(status, 409, "{body}");
    });
    let next = acquire(&daemon, "dev", "successor", 60);
    let current = json!({"status": "created", "version": 2});
    let result = json!({"current": true});
    assert_eq!(
        with_lease(&daemon, "PUT", &resource, &next, Some(current.clone())).0,
        200
    );
    assert_eq!(
        with_lease(&daemon, "PUT", &output, &next, Some(result.clone())).0,
        200
    );
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config);
    proxy.forward_held();
    wait_until(
        "late stage tombstone answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", &resource, None), (200, current));
    assert_eq!(daemon.request("GET", &output, None), (200, result));
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources"), None).1,
        json!(["Worker"])
    );
    assert_eq!(
        daemon
            .request("GET", &format!("{STAGE}/replaced-resources"), None)
            .1,
        json!([])
    );
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!(["dev"])
    );
}

#[test]
fn a_late_whole_stack_batch_cannot_erase_recreated_state() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    let first = acquire(&daemon, "zzz", "first", 60);
    let old = json!({"status": "replaced"});
    // Legacy State can belong to a stage which never acquired a Stack lease.
    bucket.put(
        "_organism/state/shop/aaa/resources/Legacy.json",
        &old.to_string(),
    );
    bucket.put(
        "_organism/state/shop/zzz/resources/Worker.json",
        &old.to_string(),
    );
    bucket.put(
        "_organism/state/shop/zzz/output.json",
        "{\"previous\":true}",
    );
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!(["aaa", "zzz"])
    );
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/zzz.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let deleting =
            scope.spawn(|| with_lease(&daemon, "DELETE", "/state/stacks/shop", &first, None));
        wait_until(
            "held later batch tombstone",
            Duration::from_secs(10),
            || proxy.holding().then_some(()),
        );
        // The earlier stage was committed, but a rival cannot acquire a
        // stage or write it while the stack-wide delete owns the gate.
        assert_eq!(
            daemon
                .request(
                    "GET",
                    "/state/stacks/shop/stages/aaa/resources/Legacy",
                    None
                )
                .1,
            Value::Null
        );
        let (acquired, pending) = std::sync::mpsc::channel();
        let daemon_ref = &daemon;
        let rival = scope.spawn(move || {
            let response = daemon_ref.request(
                "POST",
                "/state/stacks/shop/stages/aaa/lease",
                Some(json!({"holder": "waiting"})),
            );
            acquired.send(response).unwrap();
        });
        let (written, blocked) = std::sync::mpsc::channel();
        let daemon_ref = &daemon;
        let first_ref = &first;
        let write = scope.spawn(move || {
            written
                .send(with_lease(
                    daemon_ref,
                    "PUT",
                    "/state/stacks/shop/stages/zzz/resources/Blocked",
                    first_ref,
                    Some(json!({"blocked": true})),
                ))
                .unwrap();
        });
        assert!(
            pending.recv_timeout(Duration::from_millis(300)).is_err(),
            "acquire passed the stack gate"
        );
        assert!(
            blocked.recv_timeout(Duration::from_millis(300)).is_err(),
            "stage write passed the stack gate"
        );
        let start = Instant::now();
        assert_eq!(
            with_lease(
                &daemon,
                "PUT",
                "/state/stacks/shop/stages/zzz/lease",
                &first,
                None
            )
            .0,
            200
        );
        assert_eq!(
            with_lease(
                &daemon,
                "DELETE",
                "/state/stacks/shop/stages/zzz/lease",
                &first,
                None
            )
            .0,
            204
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        let (status, body) = deleting.join().unwrap();
        assert_eq!(status, 409, "{body}");
        let (status, body) = pending.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(status, 201, "{body}");
        assert_eq!(
            blocked.recv_timeout(Duration::from_secs(10)).unwrap().0,
            409
        );
        assert_eq!(
            with_lease(
                &daemon,
                "DELETE",
                "/state/stacks/shop/stages/aaa/lease",
                body["token"].as_str().unwrap(),
                None
            )
            .0,
            204
        );
        rival.join().unwrap();
        write.join().unwrap();
    });
    let next = acquire(&daemon, "zzz", "successor", 60);
    let resource = "/state/stacks/shop/stages/zzz/resources/Worker";
    let output = "/state/stacks/shop/stages/zzz/output";
    let current = json!({"status": "created", "generation": 2});
    assert_eq!(
        with_lease(&daemon, "PUT", resource, &next, Some(current.clone())).0,
        200
    );
    assert_eq!(
        with_lease(&daemon, "PUT", output, &next, Some(json!({"new": true}))).0,
        200
    );
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config);
    proxy.forward_held();
    wait_until(
        "late batch tombstone answered",
        Duration::from_secs(10),
        || (proxy.forwarded_answers() > 0).then_some(()),
    );
    assert_eq!(daemon.request("GET", resource, None), (200, current));
    assert_eq!(
        daemon.request("GET", output, None),
        (200, json!({"new": true}))
    );
    assert_eq!(
        daemon
            .request(
                "GET",
                "/state/stacks/shop/stages/aaa/resources/Legacy",
                None
            )
            .1,
        Value::Null
    );
    assert_eq!(
        daemon
            .request("GET", "/state/stacks/shop/stages/aaa/resources", None)
            .1,
        json!([])
    );
    assert_eq!(
        daemon
            .request(
                "GET",
                "/state/stacks/shop/stages/aaa/replaced-resources",
                None
            )
            .1,
        json!([])
    );
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!(["zzz"])
    );
    // Deletion/recreation of the same logical stack and stage is safe too.
    assert_eq!(
        with_lease(&daemon, "DELETE", "/state/stacks/shop", &next, None).0,
        204
    );
    assert_eq!(daemon.request("GET", "/state/stacks", None).1, json!([]));
    assert_eq!(daemon.request("GET", output, None).1, Value::Null);
    assert_eq!(
        with_lease(
            &daemon,
            "DELETE",
            "/state/stacks/shop/stages/zzz/lease",
            &next,
            None
        )
        .0,
        204
    );
    let third = acquire(&daemon, "zzz", "recreated", 60);
    assert_eq!(
        with_lease(
            &daemon,
            "PUT",
            resource,
            &third,
            Some(json!({"again": true}))
        )
        .0,
        200
    );
    assert_eq!(
        daemon.request("GET", resource, None).1,
        json!({"again": true})
    );
    assert_eq!(daemon.request("GET", output, None).1, Value::Null);
    assert_eq!(
        daemon.request("GET", "/state/stacks/shop/stages", None).1,
        json!(["zzz"])
    );
}

#[test]
fn whole_stack_delete_rechecks_a_release_before_tombstoning_other_stages() {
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
    let token = acquire(&daemon, "zzz", "first", 60);
    let legacy = "/state/stacks/shop/stages/aaa/resources/Legacy";
    let original = json!({"status": "replaced"});
    bucket.put(
        "_organism/state/shop/aaa/resources/Legacy.json",
        &original.to_string(),
    );
    proxy.hold_first_response_matching(&format!(
        "PUT /{}/_organism/stack-leases/shop/zzz.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let release = scope.spawn(|| {
            with_lease(
                &daemon,
                "DELETE",
                "/state/stacks/shop/stages/zzz/lease",
                &token,
                None,
            )
        });
        wait_until(
            "committed release with held response",
            Duration::from_secs(10),
            || proxy.holding_response().then_some(()),
        );
        let stored: Value =
            serde_json::from_str(&bucket.get("_organism/stack-leases/shop/zzz.json").unwrap())
                .unwrap();
        assert_eq!(stored["expiresAt"], 0, "release did not commit: {stored}");
        let (status, body) = with_lease(&daemon, "DELETE", "/state/stacks/shop", &token, None);
        assert_eq!(status, 409, "{body}");
        assert_eq!(daemon.request("GET", legacy, None), (200, original));
        assert_eq!(
            daemon.request("GET", "/state/stacks/shop/stages", None).1,
            json!(["aaa"])
        );
        proxy.drop_held_response();
        let _ = release.join().unwrap();
    });
}

#[test]
fn whole_stack_delete_maps_a_presenting_stage_release_to_conflict() {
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
    let token = acquire(&daemon, "zzz", "first", 60);
    let legacy = "/state/stacks/shop/stages/aaa/resources/Legacy";
    let presenting = "/state/stacks/shop/stages/zzz/resources/Worker";
    bucket.put(
        "_organism/state/shop/aaa/resources/Legacy.json",
        "{\"old\":true}",
    );
    bucket.put(
        "_organism/state/shop/zzz/resources/Worker.json",
        "{\"old\":true}",
    );
    // Hold the presenting stage's journal PUT after the earlier stage's
    // tombstone lands. The release commits in SeaweedFS but its reply never
    // reaches organismd, so the in-memory watcher still names the old holder.
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/state-journal/shop/zzz/",
        bucket.name
    ));
    thread::scope(|scope| {
        let deleting =
            scope.spawn(|| with_lease(&daemon, "DELETE", "/state/stacks/shop", &token, None));
        wait_until(
            "held presenting stage tombstone",
            Duration::from_secs(10),
            || proxy.holding().then_some(()),
        );
        assert_eq!(daemon.request("GET", legacy, None).1, Value::Null);
        proxy.hold_first_response_matching(&format!(
            "PUT /{}/_organism/stack-leases/shop/zzz.json",
            bucket.name
        ));
        let release = scope.spawn(|| {
            with_lease(
                &daemon,
                "DELETE",
                "/state/stacks/shop/stages/zzz/lease",
                &token,
                None,
            )
        });
        wait_until(
            "committed mid-delete release",
            Duration::from_secs(10),
            || proxy.holding_response().then_some(()),
        );
        let stored: Value =
            serde_json::from_str(&bucket.get("_organism/stack-leases/shop/zzz.json").unwrap())
                .unwrap();
        assert_eq!(stored["expiresAt"], 0, "release did not commit: {stored}");
        proxy.forward_held();
        wait_until(
            "abandoned journal request answered",
            Duration::from_secs(10),
            || (proxy.forwarded_answers() > 0).then_some(()),
        );
        let (status, body) = deleting.join().unwrap();
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            daemon.request("GET", presenting, None).1,
            json!({"old": true})
        );
        assert_eq!(daemon.request("GET", legacy, None).1, Value::Null);
        proxy.drop_held_response();
        let _ = release.join().unwrap();
    });
}

#[test]
fn a_lease_taken_during_a_whole_stack_delete_waits_for_it() {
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
    // prod has state but, once released, no live lease.
    let prod = acquire(&daemon, "prod", "ci", 60);
    let (status, _) = with_lease(
        &daemon,
        "PUT",
        "/state/stacks/shop/stages/prod/resources/Db",
        &prod,
        Some(json!({})),
    );
    assert_eq!(status, 200);
    let (status, _) = with_lease(
        &daemon,
        "DELETE",
        "/state/stacks/shop/stages/prod/lease",
        &prod,
        None,
    );
    assert_eq!(status, 204);
    let dev = acquire(&daemon, "dev", "laptop", 60);

    // The delete stalls in storage, and a rival asks for prod meanwhile.
    proxy.stall();
    let (deleted, acquired) = thread::scope(|scope| {
        let delete =
            scope.spawn(|| with_lease(&daemon, "DELETE", "/state/stacks/shop", &dev, None));
        thread::sleep(Duration::from_millis(300));
        let rival = scope.spawn(|| {
            let response = daemon.request(
                "POST",
                "/state/stacks/shop/stages/prod/lease",
                Some(json!({ "holder": "rival" })),
            );
            // What the rival reads the moment it holds the lease.
            let (_, read) =
                daemon.request("GET", "/state/stacks/shop/stages/prod/resources/Db", None);
            (response, read)
        });
        thread::sleep(Duration::from_millis(300));
        proxy.resume();
        (delete.join().unwrap(), rival.join().unwrap())
    });

    let (status, body) = deleted;
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let ((status, body), read) = acquired;
    assert_eq!(status, 201, "{body}\n{}", daemon.logs());
    // The rival got the lease only once prod's state was already gone.
    assert_eq!(
        read,
        Value::Null,
        "the rival took prod's lease and read state about to be deleted"
    );
    let (_, body) = daemon.request("GET", "/state/stacks/shop/stages/prod/resources", None);
    assert_eq!(body, json!([]));
}
