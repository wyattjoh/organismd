//! organismd checks the Stack lease a deploy presents on the routes that
//! change Apps, so a deploy that lost its lease can't race the next one,
//! while operators, who present none, keep working.

mod harness;

use std::thread;
use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, Proxy, TestBucket, greeter, only_worker, wait_until};
use serde_json::{Value, json};

const STAGE: &str = "/state/stacks/shop/stages";
/// How long a request is given to reach the held bucket request.
const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

/// A Stack lease of stack `shop` as a deploy presents it.
struct Lease {
    stage: String,
    token: String,
}

impl Lease {
    fn take(daemon: &Daemon, stage: &str, ttl_seconds: u64) -> Self {
        let (status, body) = daemon.request(
            "POST",
            &format!("{STAGE}/{stage}/lease"),
            Some(json!({ "holder": "a deploy", "ttlSeconds": ttl_seconds })),
        );
        assert_eq!(status, 201, "acquire: {body}\n{}", daemon.logs());
        Self {
            stage: stage.to_string(),
            token: body["token"].as_str().unwrap().to_string(),
        }
    }

    fn release(&self, daemon: &Daemon) {
        let (status, body) = self.request(
            daemon,
            "DELETE",
            &format!("{STAGE}/{}/lease", self.stage),
            None,
        );
        assert_eq!(status, 204, "release: {body}");
    }

    fn request(
        &self,
        daemon: &Daemon,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        daemon.request_with(
            method,
            path,
            &[
                ("Organism-Stack-Lease", &self.token),
                ("Organism-Stack", "shop"),
                ("Organism-Stage", &self.stage),
            ],
            body,
        )
    }
}

fn app() -> Value {
    json!({ "name": "shop", "owner": "alchemy:shop" })
}

/// A daemon whose bucket requests go through `proxy`.
fn proxied(harness: &Harness, bucket: &TestBucket, proxy: &Proxy) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    )
}

fn wait_held(proxy: &Proxy) {
    wait_until("a held bucket request", HOLD_TIMEOUT, || {
        proxy.holding().then_some(())
    });
}

/// Forwards the held bucket request and waits until SeaweedFS has answered it, so
/// a write it carries has landed before the test looks.
fn forward_held_and_wait(proxy: &Proxy) {
    let answered = proxy.forwarded_answers();
    proxy.forward_held();
    wait_until(
        "the forwarded bucket request to be answered",
        HOLD_TIMEOUT,
        || (proxy.forwarded_answers() > answered).then_some(()),
    );
}

#[test]
fn a_commit_whose_lease_expires_before_its_artifact_is_read_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    assert_eq!(
        body["managedBy"],
        json!({ "stack": "shop", "stage": "dev" })
    );
    let (status, body) = lease.request(&daemon, "POST", "/artifacts", Some(greeter("v1")));
    assert_eq!(status, 201, "stage: {body}");
    let artifact = body["id"].as_str().unwrap().to_string();
    lease.release(&daemon);

    // The Commit arrives under a live lease, then waits on the bucket for
    // its Artifact until the lease has run out.
    let lease = Lease::take(&daemon, "dev", 2);
    proxy.hold_matching(&format!("_organism/artifacts/{artifact}"));
    let (status, body) = thread::scope(|scope| {
        let commit = scope.spawn(|| {
            lease.request(
                &daemon,
                "POST",
                "/apps/shop/commit",
                Some(only_worker("shop", &artifact)),
            )
        });
        thread::sleep(Duration::from_millis(2500));
        proxy.release_held();
        commit.join().unwrap()
    });
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("expired"),
        "{body}"
    );
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], Value::Null, "no Deployment: {app}");

    // Staging under the expired lease is refused too.
    let (status, body) = lease.request(&daemon, "POST", "/artifacts", Some(greeter("v2")));
    assert_eq!(status, 409, "{body}");

    // An operator presents no lease, and Commits as before.
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &artifact)),
    );
    assert_eq!(status, 200, "operator commit: {body}\n{}", daemon.logs());
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
}

#[test]
fn a_change_under_a_lost_or_foreign_lease_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let (status, body) = lease.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 512 })),
    );
    assert_eq!((status, &body["memoryMb"]), (200, &json!(512)), "{body}");

    // The deploy lost its lease, so its PATCH and delete change nothing.
    lease.release(&daemon);
    let (status, body) = lease.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 256 })),
    );
    assert_eq!(status, 409, "{body}");
    let (status, body) = lease.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{body}");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["memoryMb"], 512, "{app}");
    assert_eq!(app["deleting"], false);

    // Another stage's live lease doesn't manage the App.
    let prod = Lease::take(&daemon, "prod", 60);
    let (status, body) = prod.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 256 })),
    );
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("managed by stack shop stage dev"),
        "{body}"
    );
    let (status, body) = prod.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{body}");

    // A lease token without its stack and stage is malformed, as are a
    // stack and stage without a token, and a token that isn't text; none is
    // taken for an operator's request.
    let malformed: [&[(&str, &str)]; 3] = [
        &[("Organism-Stack-Lease", &prod.token)],
        &[("Organism-Stack", "shop"), ("Organism-Stage", "dev")],
        &[
            ("Organism-Stack-Lease", "t\u{f6}ken"),
            ("Organism-Stack", "shop"),
            ("Organism-Stage", "dev"),
        ],
    ];
    for headers in malformed {
        let (status, body) = daemon.request_with(
            "PATCH",
            "/apps/shop",
            headers,
            Some(json!({ "memoryMb": 256 })),
        );
        assert_eq!(status, 400, "{headers:?}: {body}");
    }

    // The App remembers its managers across a restart.
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(
        app["managedBy"],
        json!({ "stack": "shop", "stage": "dev" }),
        "{app}"
    );
    let (status, _) = prod.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 256 })),
    );
    assert_eq!(status, 409);

    // An operator presents no lease, and changes and deletes the App as before.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 })));
    assert_eq!(status, 200, "{body}");
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 512 })),
    );
    assert_eq!(status, 200, "the managing stage's new lease: {body}");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
}

#[test]
fn an_owner_changes_only_through_an_adopt_under_a_held_lease() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let dev = Lease::take(&daemon, "dev", 60);
    let (status, body) = dev.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let takeover = json!({ "owner": "alchemy:worker", "adopt": true });

    // Without `adopt`, a changed owner is a conflict; the same owner isn't.
    let (status, body) = dev.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "owner": "alchemy:worker" })),
    );
    assert_eq!(status, 409, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("alchemy:shop") && error.contains("adopt"),
        "{body}"
    );
    let (status, body) = dev.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "owner": "alchemy:shop" })),
    );
    assert_eq!(status, 200, "{body}");

    // A takeover needs a held Stack lease, and changes nothing but the owner.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(takeover.clone()));
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("Stack lease"),
        "{body}"
    );
    let (status, body) = dev.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "owner": "alchemy:worker", "adopt": true, "memoryMb": 512 })),
    );
    assert_eq!(status, 400, "{body}");
    let (status, body) = dev.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "adopt": true })),
    );
    assert_eq!(status, 400, "{body}");
    let lost = Lease::take(&daemon, "lost", 60);
    lost.release(&daemon);
    let (status, body) = lost.request(&daemon, "PATCH", "/apps/shop", Some(takeover.clone()));
    assert_eq!(status, 409, "{body}");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["owner"], "alchemy:shop", "{app}");

    // Under a held lease, even another stage's, the takeover moves the App
    // to that stage and records whom it took the App from.
    let prod = Lease::take(&daemon, "prod", 60);
    let (status, body) = prod.request(&daemon, "PATCH", "/apps/shop", Some(takeover.clone()));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(body["owner"], "alchemy:worker", "{body}");
    assert_eq!(body["previousOwner"], "alchemy:shop", "{body}");
    assert_eq!(
        body["managedBy"],
        json!({ "stack": "shop", "stage": "prod" })
    );
    let (status, body) = prod.request(&daemon, "PATCH", "/apps/shop", Some(takeover.clone()));
    assert_eq!(status, 200, "a repeated takeover: {body}");
    assert_eq!(body["previousOwner"], "alchemy:shop", "{body}");
    let (status, body) = dev.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "memoryMb": 512 })),
    );
    assert_eq!(status, 409, "the old stage no longer manages it: {body}");

    // The Registry record keeps it across a restart.
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["owner"], "alchemy:worker", "{app}");
    assert_eq!(app["previousOwner"], "alchemy:shop", "{app}");
    assert_eq!(
        app["managedBy"],
        json!({ "stack": "shop", "stage": "prod" })
    );
}

#[test]
fn a_leased_change_to_an_app_no_stack_manages_needs_an_adopt() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    // An operator creates both Apps without a lease, so no stack manages them.
    for name in ["shop", "blog"] {
        let (status, body) = daemon.request(
            "POST",
            "/apps",
            Some(json!({ "name": name, "owner": format!("alchemy:{name}") })),
        );
        assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
        assert_eq!(body["managedBy"], Value::Null, "{body}");
    }
    let dev = Lease::take(&daemon, "dev", 60);
    let artifact = stage_with(&dev, &daemon, greeter("v1"));

    // The lease is live and its holder an admin, but its stack doesn't
    // manage the App.
    let changes = [
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 }))),
        // The owner it already has, without `adopt`, takes nothing over.
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "owner": "alchemy:shop" })),
        ),
        (
            "POST",
            "/apps/shop/commit",
            Some(only_worker("shop", &artifact)),
        ),
        ("DELETE", "/apps/shop", None),
    ];
    for (method, path, change) in changes {
        let (status, body) = dev.request(&daemon, method, path, change);
        assert_eq!(status, 409, "{method} {path}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("no stack manages App shop") && error.contains("--adopt"),
            "{method} {path}: {body}"
        );
    }
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["memoryMb"], Value::Null, "{app}");
    assert_eq!(app["version"], Value::Null, "{app}");
    assert_eq!(app["deleting"], false, "{app}");

    // An operator presents no lease, and changes it as before; naming the
    // owner it has binds it to no stack.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!((status, &body["memoryMb"]), (200, &json!(512)), "{body}");
    let (status, body) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "owner": "alchemy:shop", "adopt": true })),
    );
    assert_eq!((status, &body["managedBy"]), (200, &Value::Null), "{body}");

    // A takeover binds it to the lease's stack and stage, whether it changes
    // the owner or the App already had it, as one from before leased creates.
    let takeovers = [
        ("shop", "alchemy:shop", Value::Null),
        ("blog", "alchemy:worker", json!("alchemy:blog")),
    ];
    for (name, owner, previous) in &takeovers {
        let (status, body) = dev.request(
            &daemon,
            "PATCH",
            &format!("/apps/{name}"),
            Some(json!({ "owner": owner, "adopt": true })),
        );
        assert_eq!(status, 200, "{name}: {body}\n{}", daemon.logs());
        assert_eq!(body["owner"], *owner, "{body}");
        assert_eq!(body["previousOwner"], *previous, "{body}");
        assert_eq!(
            body["managedBy"],
            json!({ "stack": "shop", "stage": "dev" }),
            "{body}"
        );
    }
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    let (status, body) = dev.request(
        &daemon,
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &artifact)),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (status, body) = dev.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    // An operator still deletes an App a stack manages.
    let (status, body) = daemon.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{body}");
}

#[test]
fn a_change_whose_lease_is_taken_over_while_it_writes_is_abandoned() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());

    // The PATCH passed its check and its Registry write is on its way when
    // the lease passes to the next deploy.
    proxy.hold_matching("_organism/apps/shop.json");
    let (status, body) = thread::scope(|scope| {
        let patch = scope.spawn(|| {
            lease.request(
                &daemon,
                "PATCH",
                "/apps/shop",
                Some(json!({ "memoryMb": 512 })),
            )
        });
        wait_held(&proxy);
        lease.release(&daemon);
        Lease::take(&daemon, "dev", 60);
        proxy.release_held();
        patch.join().unwrap()
    });
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("ran out before"),
        "{body}"
    );
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["memoryMb"], Value::Null, "{app}");

    // Nor did it land in the Registry.
    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["memoryMb"], Value::Null, "{app}");
}

/// A Worker that sends to Queue `jobs`, and consumes it when `consume`.
fn queued(greeting: &str, consume: bool) -> Value {
    let mut queues = json!({ "producers": [{ "binding": "JOBS", "queue": "jobs" }] });
    if consume {
        queues["consumers"] = json!([{ "queue": "jobs" }]);
    }
    json!({
        "module": {
            "name": "worker.js",
            "content": "export default { fetch(request, env) { return new Response(env.GREETING); }, queue(batch) { batch.ackAll(); } };",
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "GREETING": greeting },
            "queues": queues,
        },
    })
}

fn stage_with(lease: &Lease, daemon: &Daemon, artifact: Value) -> String {
    let (status, body) = lease.request(daemon, "POST", "/artifacts", Some(artifact));
    assert_eq!(status, 201, "stage: {body}");
    body["id"].as_str().unwrap().to_string()
}

fn commit_with(lease: &Lease, daemon: &Daemon, artifact: &str) -> (u16, Value) {
    lease.request(
        daemon,
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", artifact)),
    )
}

#[test]
fn a_commit_whose_lease_is_lost_mid_deploy_finishes_and_answers_409() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let first = stage_with(&lease, &daemon, queued("v1", false));
    let (status, body) = commit_with(&lease, &daemon, &first);
    assert_eq!(status, 200, "v1: {body}\n{}", daemon.logs());
    let first_version = body["version"].as_str().unwrap().to_string();

    // v2's Registry record is written and its Instance published when the
    // lease passes to the next deploy, during the cleanup that follows. The
    // Commit runs on to the end regardless.
    let consuming = stage_with(&lease, &daemon, queued("v2", true));
    proxy.hold_first_response_matching("list-type=2&prefix=_organism%2Fsecrets%2F");
    let (next, (status, body)) = thread::scope(|scope| {
        let commit = scope.spawn(|| commit_with(&lease, &daemon, &consuming));
        wait_until("the held Registry answer", HOLD_TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        lease.release(&daemon);
        let next = Lease::take(&daemon, "dev", 60);
        proxy.forward_held_response();
        (next, commit.join().unwrap())
    });
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Stack lease was lost"),
        "{body}"
    );
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let served = app["version"].as_str().expect("a Version is recorded");
    assert_ne!(served, first_version, "{app}");
    assert_eq!(daemon.app_get("shop", "/"), (200, "v2".to_string()));

    // The next deploy drops the Consumer, and its Commit converges.
    let dropped = stage_with(&next, &daemon, queued("v3", false));
    let (status, body) = commit_with(&next, &daemon, &dropped);
    assert_eq!(status, 200, "v3: {body}\n{}", daemon.logs());
    assert_eq!(daemon.app_get("shop", "/"), (200, "v3".to_string()));

    // And the App's Instances start again cleanly on it.
    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    wait_until(
        "the restarted App serves v3",
        Duration::from_secs(60),
        || (daemon.app_get("shop", "/") == (200, "v3".to_string())).then_some(()),
    );
}

/// A PATCH whose Registry write was sent but held is refused when its lease
/// passes to the next deploy; the write then reaches the bucket late, after
/// the record was restored and, with `replacement_write`, after the next
/// deploy wrote the same configuration again. It must not land.
fn a_refused_write_landing_late_never_survives(replacement_write: bool) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());

    proxy.hold_first_matching("_organism/apps/shop.json");
    let (next, (status, body)) = thread::scope(|scope| {
        let patch = scope.spawn(|| {
            lease.request(
                &daemon,
                "PATCH",
                "/apps/shop",
                Some(json!({ "memoryMb": 512 })),
            )
        });
        wait_held(&proxy);
        lease.release(&daemon);
        let next = Lease::take(&daemon, "dev", 60);
        (next, patch.join().unwrap())
    });
    assert_eq!(status, 409, "{body}");
    if replacement_write {
        let (status, body) = next.request(
            &daemon,
            "PATCH",
            "/apps/shop",
            Some(json!({ "memoryMb": 256 })),
        );
        assert_eq!(status, 200, "the next deploy's write: {body}");
    }
    forward_held_and_wait(&proxy);

    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let expected = if replacement_write {
        json!(256)
    } else {
        Value::Null
    };
    assert_eq!(app["memoryMb"], expected, "{app}");
}

#[test]
fn a_refused_write_landing_after_its_repair_never_survives() {
    a_refused_write_landing_late_never_survives(false);
}

#[test]
fn a_refused_write_landing_after_the_next_deploys_write_never_survives() {
    a_refused_write_landing_late_never_survives(true);
}

#[test]
fn a_request_held_while_its_app_is_replaced_leaves_the_replacement_alone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    let (status, body) = dev.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let (status, body) = dev.request(&daemon, "POST", "/artifacts", Some(greeter("v1")));
    assert_eq!(status, 201, "stage: {body}");
    let artifact = body["id"].as_str().unwrap().to_string();

    // A restarted daemon reads the lease from the bucket the first time it
    // is presented, and that read is held.
    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    proxy.hold_matching("_organism/stack-leases/shop/dev.json");
    let (commit, delete) = thread::scope(|scope| {
        let commit = scope.spawn(|| {
            dev.request(
                &daemon,
                "POST",
                "/apps/shop/commit",
                Some(only_worker("shop", &artifact)),
            )
        });
        let delete = scope.spawn(|| dev.request(&daemon, "DELETE", "/apps/shop", None));
        wait_held(&proxy);

        // Meanwhile an operator deletes the App, and another stage creates
        // one of the same name.
        let (status, body) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 204, "operator delete: {body}");
        let prod = Lease::take(&daemon, "prod", 60);
        let (status, body) = prod.request(&daemon, "POST", "/apps", Some(app()));
        assert_eq!(status, 201, "the replacement: {body}");

        proxy.release_held();
        (commit.join().unwrap(), delete.join().unwrap())
    });
    assert_eq!(commit.0, 409, "commit: {}", commit.1);
    assert_eq!(delete.0, 409, "delete: {}", delete.1);
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(
        app["managedBy"],
        json!({ "stack": "shop", "stage": "prod" })
    );
    assert_eq!(app["version"], Value::Null, "{app}");
    assert_eq!(app["deleting"], false, "{app}");
}

#[test]
fn a_started_delete_waiting_on_its_stack_lease_cannot_remove_a_replacement() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    let (status, body) = dev.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "{body}");
    daemon.stop();

    // The first leased DELETE has started but waits for the restarted daemon
    // to read its Stack lease. An operator DELETE completes and the name is
    // reused before that started request may proceed.
    let daemon = proxied(&harness, &bucket, &proxy);
    proxy.hold_matching("_organism/stack-leases/shop/dev.json");
    let deleted = thread::scope(|scope| {
        let queued = scope.spawn(|| dev.request(&daemon, "DELETE", "/apps/shop", None));
        wait_held(&proxy);
        let (status, body) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 204, "old App: {body}");
        daemon.create_app_with(app());
        bucket.put("shop/replacement", "must survive");
        proxy.forward_held();
        queued.join().unwrap()
    });
    assert_eq!(deleted.0, 409, "stale DELETE: {}", deleted.1);
    assert!(
        deleted.1["error"]
            .as_str()
            .unwrap()
            .contains("deleted and created again"),
        "{}",
        deleted.1
    );
    assert_eq!(
        bucket.get("shop/replacement").as_deref(),
        Some("must survive")
    );
    let (status, replacement) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{replacement}");
    assert_eq!(replacement["deleting"], false, "{replacement}");
}

#[test]
fn lost_lease_cannot_repair_an_uncommitted_delete_into_a_tombstone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "{body}");
    bucket.put("shop/leftover", "must survive");

    // Drop the initial tombstone PUT after the lease is released, and
    // refuse the first conditional live fallback. Without a Stack-lease
    // fence, the next (unconditional) tombstone repair would succeed and
    // allow this stale DELETE to destroy the Prefix.
    let key = format!("PUT /{}/_organism/apps/shop.json", bucket.name);
    proxy.hold_first_matching(&key);
    let (status, body) = thread::scope(|scope| {
        let deleting = scope.spawn(|| lease.request(&daemon, "DELETE", "/apps/shop", None));
        wait_held(&proxy);
        proxy.refuse_first_matching(&key);
        lease.release(&daemon);
        let result = deleting.join().unwrap();
        proxy.release_held();
        result
    });
    assert_eq!(status, 409, "{body}");
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("must survive"));
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_ne!(record["deleting"], true, "{record}");
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(
        app["deleting"], true,
        "the uncertain App remains delete-only: {app}"
    );
    let (status, response) =
        daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 })));
    assert_eq!(status, 409, "{response}");

    let successor = Lease::take(&daemon, "dev", 60);
    let (status, response) = successor.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleted"], true, "{record}");
}

#[test]
fn an_abandoned_create_landing_after_its_name_was_reused_and_deleted_never_resurrects() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);

    // The create's Registry write, conditional on the record's absence, is
    // on its way when the lease passes to the next deploy.
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    let (next, (status, body)) = thread::scope(|scope| {
        let create = scope.spawn(|| lease.request(&daemon, "POST", "/apps", Some(app())));
        wait_held(&proxy);
        lease.release(&daemon);
        let next = Lease::take(&daemon, "dev", 60);
        (next, create.join().unwrap())
    });
    assert_eq!(status, 409, "{body}");

    // The next deploy creates the App under that name and deletes it again,
    // and only then does the refused write reach the bucket.
    let (status, body) = next.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "the next deploy's create: {body}");
    let (status, body) = next.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "the next deploy's delete: {body}");
    forward_held_and_wait(&proxy);

    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 404, "the refused create came back: {body}");
}

#[test]
fn a_create_after_a_failed_repair_never_writes_back_the_refused_create() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = proxied(&harness, &bucket, &proxy);
    let first = Lease::take(&daemon, "dev", 60);

    // Create A's write is on its way when its lease passes to the next
    // deploy, and every attempt to restore the record after it fails.
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    let (second, (status, body)) = thread::scope(|scope| {
        let create = scope.spawn(|| first.request(&daemon, "POST", "/apps", Some(app())));
        wait_held(&proxy);
        proxy.refuse_matching(Some("_organism/apps/shop.json"));
        first.release(&daemon);
        let second = Lease::take(&daemon, "dev", 60);
        (second, create.join().unwrap())
    });
    assert_eq!(status, 409, "{body}");

    // A's refused write lands late, with nothing there to stop it.
    forward_held_and_wait(&proxy);
    proxy.refuse_matching(None);
    assert!(
        bucket
            .get("_organism/apps/shop.json")
            .is_some_and(|record| record.contains("alchemy:shop")),
        "A's write landed"
    );

    // Create B finishes A's pending repair, then its own write is refused
    // the same way; its repair must not write A back.
    let b = json!({ "name": "shop", "owner": "alchemy:b" });
    proxy.hold_first_matching("alchemy:b");
    let (status, body) = thread::scope(|scope| {
        let create = scope.spawn(|| second.request(&daemon, "POST", "/apps", Some(b)));
        wait_held(&proxy);
        second.release(&daemon);
        Lease::take(&daemon, "dev", 60);
        let refused = create.join().unwrap();
        proxy.release_held();
        refused
    });
    assert_eq!(status, 409, "{body}");

    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 404, "a refused create came back: {body}");
}
