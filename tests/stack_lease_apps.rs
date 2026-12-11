//! organismd checks the Stack lease a deploy presents on the routes that
//! change Apps, so a deploy that lost its lease can't race the next one,
//! while operators, who present none, keep working.

mod harness;

use std::thread;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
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

/// A daemon whose bucket requests, celld's included, go through `proxy`.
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
fn a_commit_whose_lease_expires_before_celld_deploy_is_refused() {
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
        Some(json!({ "placementWeight": 2 })),
    );
    assert_eq!(
        (status, &body["placementWeight"]),
        (200, &json!(2)),
        "{body}"
    );

    // The deploy lost its lease, so its PATCH and delete change nothing.
    lease.release(&daemon);
    let (status, body) = lease.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "placementWeight": 1 })),
    );
    assert_eq!(status, 409, "{body}");
    let (status, body) = lease.request(&daemon, "DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{body}");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["placementWeight"], 2, "{app}");
    assert_eq!(app["deleting"], false);

    // Another stage's live lease doesn't manage the App.
    let prod = Lease::take(&daemon, "prod", 60);
    let (status, body) = prod.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "placementWeight": 1 })),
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
            Some(json!({ "placementWeight": 1 })),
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
        Some(json!({ "placementWeight": 1 })),
    );
    assert_eq!(status, 409);

    // An operator presents no lease, and changes and deletes the App as before.
    let (status, body) =
        daemon.request("PATCH", "/apps/shop", Some(json!({ "placementWeight": 1 })));
    assert_eq!(status, 200, "{body}");
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(
        &daemon,
        "PATCH",
        "/apps/shop",
        Some(json!({ "placementWeight": 2 })),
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
        Some(json!({ "owner": "alchemy:worker", "adopt": true, "placementWeight": 2 })),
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
        Some(json!({ "placementWeight": 2 })),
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
                Some(json!({ "placementWeight": 2 })),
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
    assert_eq!(app["placementWeight"], Value::Null, "{app}");

    // Nor did it land in the Registry.
    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["placementWeight"], Value::Null, "{app}");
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

    // celld deploy has published the new Consumer's attachment and is about
    // to move the named Deployment pointer when the lease passes to the
    // next deploy. It runs on to the end regardless.
    let consuming = stage_with(&lease, &daemon, queued("v2", true));
    proxy.hold_first_matching(&format!(
        "PUT /{}/shop/deploy/shop/current.json",
        bucket.name
    ));
    let (next, (status, body)) = thread::scope(|scope| {
        let commit = scope.spawn(|| commit_with(&lease, &daemon, &consuming));
        wait_held(&proxy);
        lease.release(&daemon);
        let next = Lease::take(&daemon, "dev", 60);
        proxy.forward_held();
        (next, commit.join().unwrap())
    });
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("now serves Version"),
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

    // And the App's Nodes start again cleanly on it.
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
                Some(json!({ "placementWeight": 2 })),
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
            Some(json!({ "placementWeight": 1 })),
        );
        assert_eq!(status, 200, "the next deploy's write: {body}");
    }
    forward_held_and_wait(&proxy);

    daemon.stop();
    let daemon = proxied(&harness, &bucket, &proxy);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let expected = if replacement_write {
        json!(1)
    } else {
        Value::Null
    };
    assert_eq!(app["placementWeight"], expected, "{app}");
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
        daemon.request("PATCH", "/apps/shop", Some(json!({ "placementWeight": 1 })));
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

/// A daemon that brokers secrets, its bucket requests through `proxy`.
fn brokering(harness: &Harness, bucket: &TestBucket, proxy: &Proxy) -> Daemon {
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    )
}

/// The App's App tokens that Commits issued.
fn managed_tokens(bucket: &TestBucket) -> usize {
    let stored: Value = serde_json::from_str(
        &bucket
            .get("_organism/secrets/shop/tokens.json")
            .unwrap_or_else(|| r#"{"tokens":[]}"#.to_string()),
    )
    .unwrap();
    let tokens = stored["tokens"].as_array().unwrap();
    tokens
        .iter()
        .filter(|token| token["managed"] == true)
        .count()
}

fn brokered_commit(lease: &Lease, daemon: &Daemon, artifact: &str) -> (u16, Value) {
    lease.request(
        daemon,
        "POST",
        "/apps/shop/commit",
        Some({
            let mut commit = only_worker("shop", artifact);
            commit["secrets"] = json!({ "urlVar": "SECRETS_URL", "tokenVar": "SECRETS_TOKEN" });
            commit
        }),
    )
}

/// Sets the App's secrets as an operator, whose write of them is held so
/// that the App's broker lock stays taken until the proxy lets it go.
fn hold_broker_lock<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    daemon: &'scope Daemon,
    proxy: &Proxy,
) -> thread::ScopedJoinHandle<'scope, (u16, Value)> {
    proxy.hold_first_matching("/secrets.age");
    let setting = scope.spawn(move || {
        daemon.request(
            "PUT",
            "/apps/shop/secrets",
            Some(json!({ "API_KEY": "sk-canary" })),
        )
    });
    wait_held(proxy);
    setting
}

fn secret(daemon: &Daemon, token: &str) -> Value {
    let (status, body) = daemon.broker_request("/apps/shop/secrets", Some(token));
    assert_eq!(status, 200, "{body}");
    body["secrets"].clone()
}

fn secret_token(daemon: &Daemon) -> String {
    let (status, body) = daemon.request("POST", "/apps/shop/tokens", None);
    assert_eq!(status, 201, "{body}");
    body["token"].as_str().unwrap().to_string()
}

fn secret_put(bucket: &TestBucket) -> String {
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    let created = record["created"].as_u64().unwrap();
    format!(
        "PUT /{}/_organism/secrets/shop/{created}/secrets.age",
        bucket.name
    )
}

fn replace_secret(lease: &Lease, daemon: &Daemon, value: &str) -> (u16, Value) {
    lease.request(
        daemon,
        "PUT",
        "/apps/shop/secrets",
        Some(json!({ "API_KEY": value })),
    )
}

#[test]
fn secret_replacement_requires_a_live_matching_lease_or_no_headers() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "first").0, 200);
    let prod = Lease::take(&daemon, "prod", 60);
    assert_eq!(replace_secret(&prod, &daemon, "wrong-stage").0, 409);
    let other = daemon.request("POST", "/state/stacks/other/stages/dev/lease", None);
    assert_eq!(other.0, 201, "{}", other.1);
    let (status, body) = daemon.request_with(
        "PUT",
        "/apps/shop/secrets",
        &[
            ("Organism-Stack-Lease", other.1["token"].as_str().unwrap()),
            ("Organism-Stack", "other"),
            ("Organism-Stage", "dev"),
        ],
        Some(json!({"API_KEY": "wrong-stack"})),
    );
    assert_eq!(status, 409, "{body}");
    for headers in [
        vec![("Organism-Stack-Lease", dev.token.as_str())],
        vec![("Organism-Stack", "shop"), ("Organism-Stage", "dev")],
        vec![
            ("Organism-Stack-Lease", "t\u{f6}ken"),
            ("Organism-Stack", "shop"),
            ("Organism-Stage", "dev"),
        ],
    ] {
        assert_eq!(
            daemon
                .request_with(
                    "PUT",
                    "/apps/shop/secrets",
                    &headers,
                    Some(json!({"API_KEY": "malformed"}))
                )
                .0,
            400
        );
    }
    dev.release(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "released").0, 409);
    let expired = Lease::take(&daemon, "dev", 1);
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(replace_secret(&expired, &daemon, "expired").0, 409);
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "first"}));
    assert_eq!(
        daemon
            .request(
                "PUT",
                "/apps/shop/secrets",
                Some(json!({"API_KEY": "operator"}))
            )
            .0,
        200
    );
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "operator"}));
}

#[test]
fn a_queued_secret_replacement_losing_its_lease_does_not_write() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    thread::scope(|scope| {
        let setting = hold_broker_lock(scope, &daemon, &proxy);
        let queued = scope.spawn(|| replace_secret(&dev, &daemon, "queued"));
        thread::sleep(Duration::from_millis(300));
        dev.release(&daemon);
        proxy.forward_held();
        assert_eq!(setting.join().unwrap().0, 200);
        assert_eq!(queued.join().unwrap().0, 409);
    });
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "sk-canary"}));
}

#[test]
fn an_abandoned_secret_put_cannot_overwrite_the_successor_or_a_recreated_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "initial").0, 200);
    proxy.hold_first_matching(&secret_put(&bucket));
    thread::scope(|scope| {
        let abandoned = scope.spawn(|| replace_secret(&dev, &daemon, "abandoned"));
        wait_held(&proxy);
        dev.release(&daemon);
        let next = Lease::take(&daemon, "dev", 60);
        assert_eq!(abandoned.join().unwrap().0, 409);
        assert_eq!(replace_secret(&next, &daemon, "successor").0, 200);
        proxy.forward_held();
    });
    thread::sleep(Duration::from_millis(500));
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "successor"}));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    daemon.create_app_with(app());
    let fresh = secret_token(&daemon);
    assert_eq!(secret(&daemon, &fresh), json!({}));
    assert_eq!(
        daemon
            .request(
                "PUT",
                "/apps/shop/secrets",
                Some(json!({"API_KEY": "new-app"}))
            )
            .0,
        200
    );
    assert_eq!(secret(&daemon, &fresh), json!({"API_KEY": "new-app"}));
}

#[test]
fn an_abandoned_secret_put_arriving_before_the_successor_cannot_change_secrets() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "initial").0, 200);
    proxy.hold_first_matching(&secret_put(&bucket));
    let next = thread::scope(|scope| {
        let abandoned = scope.spawn(|| replace_secret(&dev, &daemon, "abandoned"));
        wait_held(&proxy);
        dev.release(&daemon);
        assert_eq!(abandoned.join().unwrap().0, 409);
        Lease::take(&daemon, "dev", 60)
    });
    // No successor secret write has changed the ETag yet. A refused request
    // forwarded NOW must not become visible to the App token, even briefly.
    forward_held_and_wait(&proxy);
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "initial"}));
    assert_eq!(replace_secret(&next, &daemon, "successor").0, 200);
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "successor"}));
}

#[test]
fn a_refused_first_secret_set_cannot_arrive_late_after_its_409() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    proxy.hold_first_matching(&secret_put(&bucket));
    thread::scope(|scope| {
        let abandoned = scope.spawn(|| replace_secret(&dev, &daemon, "abandoned"));
        wait_held(&proxy);
        dev.release(&daemon);
        assert_eq!(abandoned.join().unwrap().0, 409);
        forward_held_and_wait(&proxy);
    });
    assert_eq!(secret(&daemon, &token), json!({}));
}

#[test]
fn failed_secret_repair_blocks_fetch_until_storage_recovers() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "initial").0, 200);
    let key = secret_put(&bucket);
    proxy.hold_first_matching(&key);
    thread::scope(|scope| {
        let abandoned = scope.spawn(|| replace_secret(&dev, &daemon, "abandoned"));
        wait_held(&proxy);
        proxy.refuse_matching(Some(&key));
        dev.release(&daemon);
        assert_eq!(abandoned.join().unwrap().0, 500);
        assert_eq!(
            daemon.broker_request("/apps/shop/secrets", Some(&token)).0,
            500
        );
        proxy.refuse_matching(None);
        assert_eq!(secret(&daemon, &token), json!({"API_KEY": "initial"}));
        forward_held_and_wait(&proxy);
    });
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "initial"}));
}

#[test]
fn a_failed_repair_survives_restart_and_refuses_a_late_secret_put() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    let daemon_config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, daemon_config());
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    let token = secret_token(&daemon);
    assert_eq!(replace_secret(&dev, &daemon, "initial").0, 200);
    let key = secret_put(&bucket);
    proxy.hold_first_matching(&key);
    thread::scope(|scope| {
        let abandoned = scope.spawn(|| replace_secret(&dev, &daemon, "abandoned"));
        wait_held(&proxy);
        proxy.refuse_matching(Some(&key));
        dev.release(&daemon);
        assert_eq!(abandoned.join().unwrap().0, 500);
    });
    let keys = bucket.keys("_organism/secrets/shop");
    let intent_key = keys
        .iter()
        .find(|key| key.ends_with("/intent.json"))
        .expect("durable intent");
    let stored_intent = bucket.get(intent_key).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored_intent).unwrap()["pending"],
        true
    );
    assert!(!stored_intent.contains("API_KEY") && !stored_intent.contains("initial"));
    let secret_key = keys
        .iter()
        .find(|key| key.ends_with("/secrets.age"))
        .expect("encrypted secret set");
    let previous_ciphertext = bucket.get(secret_key).unwrap();
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, daemon_config());
    // The old daemon's request reaches storage after the new daemon starts.
    // The pending intent must survive restart, not just its in-memory retry.
    proxy.forward_held();
    wait_until(
        "the abandoned secret PUT to land after restart",
        HOLD_TIMEOUT,
        || (bucket.get(secret_key).as_ref() != Some(&previous_ciphertext)).then_some(()),
    );
    // The broker serves before restore and answers 401 until it tracks shop.
    daemon.wait_restored();
    assert_eq!(
        daemon.broker_request("/apps/shop/secrets", Some(&token)).0,
        500
    );
    proxy.refuse_matching(None);
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "initial"}));
    let next = Lease::take(&daemon, "dev", 60);
    assert_eq!(replace_secret(&next, &daemon, "successor").0, 200);
    assert_eq!(secret(&daemon, &token), json!({"API_KEY": "successor"}));
}

#[test]
fn a_secret_put_arriving_after_delete_and_recreate_cannot_affect_the_new_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let dev = Lease::take(&daemon, "dev", 60);
    assert_eq!(dev.request(&daemon, "POST", "/apps", Some(app())).0, 201);
    proxy.hold_first_matching(&secret_put(&bucket));
    thread::scope(|scope| {
        let old = scope.spawn(|| replace_secret(&dev, &daemon, "old-app"));
        wait_held(&proxy);
        dev.release(&daemon);
        assert_eq!(old.join().unwrap().0, 409);
        assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 204);
        daemon.create_app_with(app());
        let fresh = secret_token(&daemon);
        assert_eq!(
            daemon
                .request(
                    "PUT",
                    "/apps/shop/secrets",
                    Some(json!({"API_KEY": "new-app"}))
                )
                .0,
            200
        );
        proxy.forward_held();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(secret(&daemon, &fresh), json!({"API_KEY": "new-app"}));
    });
}

#[test]
fn a_commit_that_loses_its_lease_waiting_for_the_broker_issues_no_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let artifact = stage_with(&lease, &daemon, greeter("v1"));

    let (status, body) = thread::scope(|scope| {
        let setting = hold_broker_lock(scope, &daemon, &proxy);
        // The Commit waits for the broker lock the operator holds, and the
        // lease passes to the next deploy meanwhile.
        let commit = scope.spawn(|| brokered_commit(&lease, &daemon, &artifact));
        // Nothing observable shows the Commit queued on the broker lock; give it time to get there.
        thread::sleep(Duration::from_secs(1));
        lease.release(&daemon);
        Lease::take(&daemon, "dev", 60);
        proxy.forward_held();
        assert_eq!(setting.join().unwrap().0, 200);
        commit.join().unwrap()
    });
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    // Refused under the broker lock before it issued anything, so the App's
    // token record was never even written.
    let stored = bucket.get("_organism/secrets/shop/tokens.json");
    assert_eq!(stored, None, "a token was issued");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], Value::Null, "{app}");
}

#[test]
fn a_commit_that_loses_its_lease_during_token_cleanup_answers_409() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = brokering(&harness, &bucket, &proxy);
    let lease = Lease::take(&daemon, "dev", 60);
    let (status, body) = lease.request(&daemon, "POST", "/apps", Some(app()));
    assert_eq!(status, 201, "create: {body}\n{}", daemon.logs());
    let first = stage_with(&lease, &daemon, greeter("v1"));
    let (status, body) = brokered_commit(&lease, &daemon, &first);
    assert_eq!(status, 200, "v1: {body}\n{}", daemon.logs());
    let second = stage_with(&lease, &daemon, greeter("v2"));

    let (status, body) = thread::scope(|scope| {
        let commit = scope.spawn(|| brokered_commit(&lease, &daemon, &second));
        // Once the Commit has its token, the operator takes the broker lock,
        // which the Commit's cleanup of superseded tokens then waits for,
        // after its Deployment is served.
        wait_until("the Commit's token", HOLD_TIMEOUT, || {
            (managed_tokens(&bucket) == 2).then_some(())
        });
        let setting = hold_broker_lock(scope, &daemon, &proxy);
        wait_until("v2 to be served", Duration::from_secs(90), || {
            (daemon.app_get("shop", "/") == (200, "v2".to_string())).then_some(())
        });
        thread::sleep(Duration::from_millis(1500));
        lease.release(&daemon);
        Lease::take(&daemon, "dev", 60);
        proxy.forward_held();
        assert_eq!(setting.join().unwrap().0, 200);
        commit.join().unwrap()
    });
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("now serves Version"),
        "{body}"
    );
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
