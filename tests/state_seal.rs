//! Redacted values in Alchemy State are sealed with the secrets identity
//! before any State object reaches the bucket, read back as they were
//! written, and resealed in place when organismd finds older State holding
//! them in plaintext (ADR 0017).

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, TestBucket, wait_until};
use serde_json::{Value, json};

const LEASE: &str = "Organism-Stack-Lease";
const STAGE: &str = "/state/stacks/shop/stages/dev";
const RESEAL_TIMEOUT: Duration = Duration::from_secs(30);

fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string()
}

fn sealing(identity: &str) -> DaemonConfig {
    DaemonConfig {
        secrets_identity: Some(identity.to_string()),
        ..DaemonConfig::default()
    }
}

fn acquire(daemon: &Daemon, stage: &str) -> String {
    let (status, body) = daemon.request(
        "POST",
        &format!("/state/stacks/shop/stages/{stage}/lease"),
        Some(json!({ "holder": "test" })),
    );
    assert_eq!(status, 201, "acquire: {body}\n{}", daemon.logs());
    body["token"].as_str().unwrap().to_string()
}

fn put(daemon: &Daemon, path: &str, token: &str, value: &Value) -> (u16, Value) {
    daemon.request_with("PUT", path, &[(LEASE, token)], Some(value.clone()))
}

/// A Worker row as Alchemy's state encoding persists it, with `canary` as a
/// Brokered secret in its props, attributes, bindings and `old` props.
fn worker_row(canary: &str) -> Value {
    json!({
        "status": "updating",
        "logicalId": "Api",
        "props": { "env": { "API_KEY": { "__redacted__": canary }, "GREETING": "hello" } },
        "attr": { "secrets": { "__redacted__": { "API_KEY": canary } }, "url": "http://x" },
        "bindings": [{ "data": [
            { "type": "secret_text", "name": "TOKEN", "text": canary },
            { "type": "plain_text", "name": "PLAIN", "text": "visible" },
        ] }],
        "old": { "props": { "env": { "API_KEY": { "_tag": "Redacted", "value": canary } } } },
    })
}

/// Every object in the bucket whose body holds one of `canaries`.
fn holding(bucket: &TestBucket, canaries: &[&str]) -> Vec<String> {
    bucket
        .all_keys()
        .into_iter()
        .filter(|key| {
            let body = bucket.get(key).unwrap_or_default();
            canaries.iter().any(|canary| body.contains(canary))
        })
        .collect()
}

fn status_body(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Waits for the reseal pass to finish, returning `stateReseal`.
fn resealed(daemon: &Daemon) -> Value {
    wait_until("the State reseal to finish", RESEAL_TIMEOUT, || {
        let reseal = status_body(daemon)["stateReseal"].clone();
        assert_ne!(reseal["state"], "error", "{reseal}\n{}", daemon.logs());
        (reseal["state"] == "done").then_some(reseal)
    })
}

#[test]
fn redacted_values_never_reach_the_bucket_in_plaintext() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();
    let mut daemon = harness.daemon_with(&bucket, sealing(&identity));
    assert_eq!(resealed(&daemon)["rotate"], json!([]));
    let token = acquire(&daemon, "dev");

    let worker = worker_row("canary-worker-1");
    let (status, body) = put(
        &daemon,
        &format!("{STAGE}/resources/app%2FApi"),
        &token,
        &worker,
    );
    assert_eq!((status, &body), (200, &worker), "{}", daemon.logs());
    let old = json!({ "status": "replaced", "logicalId": "Db", "attr": { "password": { "__redacted__": "canary-replaced-2" } } });
    let (status, _) = put(&daemon, &format!("{STAGE}/resources/Db"), &token, &old);
    assert_eq!(status, 200);
    let output = json!({ "url": "http://x", "token": { "__redacted__": "canary-output-3" } });
    let (status, body) = put(&daemon, &format!("{STAGE}/output"), &token, &output);
    assert_eq!((status, &body), (200, &output));
    let canaries = ["canary-worker-1", "canary-replaced-2", "canary-output-3"];

    let reads = |daemon: &Daemon| {
        let get = |path: &str| daemon.request("GET", &format!("{STAGE}{path}"), None);
        assert_eq!(get("/resources/app%2FApi"), (200, worker.clone()));
        assert_eq!(get("/output"), (200, output.clone()));
        assert_eq!(get("/replaced-resources"), (200, json!([old.clone()])));
        let (_, listed) = get("/resources");
        let listed = listed.as_array().unwrap().clone();
        assert!(listed.contains(&json!("Db")) && listed.contains(&json!("app/Api")));
    };
    reads(&daemon);
    assert_eq!(holding(&bucket, &canaries), Vec::<String>::new());
    let sealed = bucket.keys("_organism/state-journal/shop/dev");
    assert!(!sealed.is_empty());
    assert!(
        sealed
            .iter()
            .any(|key| bucket.get(key).unwrap().contains("__organism_sealed__"))
    );

    // A later write copies the stage's view into a new snapshot, sealed.
    let (status, _) = put(
        &daemon,
        &format!("{STAGE}/resources/Other"),
        &token,
        &json!({ "status": "created" }),
    );
    assert_eq!(status, 200);
    assert_eq!(holding(&bucket, &canaries), Vec::<String>::new());

    // A body may not plant an envelope for organismd to open.
    let planted = json!({ "attr": { "__organism_sealed__": { "v": 1, "age": "" } } });
    let (status, body) = put(
        &daemon,
        &format!("{STAGE}/resources/Planted"),
        &token,
        &planted,
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("__organism_sealed__")
    );

    // Another daemon with the same identity reads the same values.
    daemon.stop();
    drop(daemon);
    let daemon = harness.daemon_with(&bucket, sealing(&identity));
    reads(&daemon);
    assert_eq!(resealed(&daemon)["rotate"], json!([]));
}

#[test]
fn a_deploy_holding_the_lease_reads_its_stage_digest_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();
    let mut daemon = harness.daemon_with(&bucket, sealing(&identity));
    let dev = acquire(&daemon, "dev");
    let key = |daemon: &Daemon, stage: &str, token: Option<&str>| {
        let headers: Vec<_> = token.map(|token| (LEASE, token)).into_iter().collect();
        daemon.request_with(
            "GET",
            &format!("/state/stacks/shop/stages/{stage}/digest-key"),
            &headers,
            None,
        )
    };
    let (status, body) = key(&daemon, "dev", Some(&dev));
    assert_eq!(status, 200, "{body}");
    let dev_key = body["key"].as_str().unwrap().to_string();
    assert_eq!(dev_key.len(), 64);
    assert!(!identity.to_lowercase().contains(&dev_key[..16]));
    assert_eq!(key(&daemon, "dev", Some(&dev)).1["key"], dev_key);

    // Each stage has its own key, and only its lease reads it.
    let prod = acquire(&daemon, "prod");
    let (status, body) = key(&daemon, "prod", Some(&prod));
    assert_eq!(status, 200);
    assert_ne!(body["key"], dev_key);
    assert_eq!(key(&daemon, "prod", Some(&dev)).0, 409);
    assert_eq!(key(&daemon, "prod", None).0, 409);

    // It derives from the identity alone, so it survives a restart.
    let (status, _) = daemon.request_with(
        "DELETE",
        "/state/stacks/shop/stages/dev/lease",
        &[(LEASE, &dev)],
        None,
    );
    assert_eq!(status, 204);
    daemon.stop();
    drop(daemon);
    let daemon = harness.daemon_with(&bucket, sealing(&identity));
    let dev = acquire(&daemon, "dev");
    assert_eq!(key(&daemon, "dev", Some(&dev)).1["key"], dev_key);
}

#[test]
fn without_a_secrets_identity_redacted_state_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    assert_eq!(status_body(&daemon)["stateReseal"]["state"], "unavailable");
    let token = acquire(&daemon, "dev");

    let (status, body) = put(
        &daemon,
        &format!("{STAGE}/resources/Api"),
        &token,
        &worker_row("canary-unsealed-4"),
    );
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("secrets identity"),
        "{body}"
    );
    let (status, _) = put(
        &daemon,
        &format!("{STAGE}/output"),
        &token,
        &json!({ "token": { "__redacted__": "canary-unsealed-4" } }),
    );
    assert_eq!(status, 409);
    assert_eq!(
        holding(&bucket, &["canary-unsealed-4"]),
        Vec::<String>::new()
    );

    // State without Redacted values is unaffected.
    let plain = json!({ "status": "created", "attr": { "url": "http://x" } });
    assert_eq!(
        put(&daemon, &format!("{STAGE}/resources/Api"), &token, &plain),
        (200, plain.clone())
    );
    let (status, _) = daemon.request_with(
        "GET",
        &format!("{STAGE}/digest-key"),
        &[(LEASE, &token)],
        None,
    );
    assert_eq!(status, 409);
}

#[test]
fn a_write_without_a_live_lease_is_refused_before_it_is_sealed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, sealing(&identity()));
    let token = acquire(&daemon, "dev");
    // Sealing would refuse each of these with 400.
    let refused = [
        json!({ "attr": { "__organism_sealed__": { "v": 1, "age": "" } } }),
        redacted(1001),
    ];
    let write = |token: &str, expected: u16| {
        for path in ["resources/Api", "output"] {
            for value in &refused {
                let (status, body) = put(&daemon, &format!("{STAGE}/{path}"), token, value);
                // Not the body, which echoes an accepted value.
                assert_eq!(status, expected, "{path}");
                let message = body["error"].as_str().unwrap();
                assert_eq!(message.contains("Stack lease"), expected == 409, "{body}");
            }
        }
    };
    write("not-a-lease", 409);
    write(&token, 400);
    let lease = format!("{STAGE}/lease");
    let (status, _) = daemon.request_with("DELETE", &lease, &[(LEASE, &token)], None);
    assert_eq!(status, 204);
    write(&token, 409);
    assert!(bucket.keys("_organism/state").is_empty());
}

/// A value holding `count` Redacted values.
fn redacted(count: usize) -> Value {
    let items: Vec<_> = (0..count)
        .map(|index| json!({ "__redacted__": index }))
        .collect();
    json!({ "items": items })
}

#[test]
fn a_value_over_a_sealing_limit_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, sealing(&identity()));
    let token = acquire(&daemon, "dev");
    // The path of the one item is its key, a separator and the index 0.
    let at_path = |bytes: usize, item: Value| json!({ "k".repeat(bytes - 2): [item] });
    let secret = json!({ "__redacted__": "canary-limit-5" });
    for (name, fits, over, limit) in [
        ("Items", redacted(1000), redacted(1001), "1000 Redacted"),
        (
            "Sealed",
            at_path(4096, secret.clone()),
            at_path(4097, secret),
            "4096 bytes",
        ),
        (
            "Plain",
            at_path(4096, json!("visible")),
            at_path(4097, json!("visible")),
            "4096 bytes",
        ),
    ] {
        let path = format!("{STAGE}/resources/{name}");
        let (status, body) = put(&daemon, &path, &token, &over);
        assert_eq!(status, 400, "{name}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(limit), "{name}: {message}");
        assert!(message.len() < 200, "{name} repeats the value");
        assert_eq!(daemon.request("GET", &path, None), (200, Value::Null));
        let (status, body) = put(&daemon, &path, &token, &fits);
        assert!(
            (status, &body) == (200, &fits),
            "{name}: {status} {:.300}",
            body.to_string()
        );
        assert!(daemon.request("GET", &path, None) == (200, fits), "{name}");
    }
    // Every sealed value carries the resource's name too.
    let long = format!("{STAGE}/resources/{}", "f".repeat(4097));
    let (status, body) = put(&daemon, &long, &token, &json!({}));
    assert_eq!(status, 400, "{body}");
    assert_eq!(holding(&bucket, &["canary-limit-5"]), Vec::<String>::new());
}

#[test]
fn stored_state_over_the_limits_still_opens() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // Older State the reseal pass seals, as an older organismd would have.
    let mut stored = redacted(1001);
    stored["k".repeat(5000)] = json!([{ "__redacted__": "canary-stored-6" }]);
    let api = format!("{STAGE}/resources/Api");
    bucket.put(
        "_organism/state/shop/dev/resources/Api.json",
        &stored.to_string(),
    );
    let daemon = harness.daemon_with(&bucket, sealing(&identity()));
    resealed(&daemon);
    assert_eq!(holding(&bucket, &["canary-stored-6"]), Vec::<String>::new());
    assert!(daemon.request("GET", &api, None) == (200, stored.clone()));

    // Its stage takes other writes, and only writing it again is refused.
    let token = acquire(&daemon, "dev");
    let other = format!("{STAGE}/resources/Other");
    assert_eq!(put(&daemon, &other, &token, &json!({})).0, 200);
    assert_eq!(put(&daemon, &api, &token, &stored).0, 400);
    assert!(daemon.request("GET", &api, None) == (200, stored));
}

/// A row of the legacy, unsealed State an older organismd wrote.
fn legacy(canary: &str) -> String {
    worker_row(canary).to_string()
}

#[test]
fn the_reseal_pass_seals_older_state_and_reports_what_to_rotate() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();
    // Raw legacy State of stage dev: a resource and the output.
    bucket.put(
        "_organism/state/shop/dev/resources/Legacy.json",
        &legacy("canary-raw-1"),
    );
    let output = json!({ "token": { "__redacted__": "canary-output-2" } });
    bucket.put("_organism/state/shop/dev/output.json", &output.to_string());
    // Stage prod as the journal left it: a shadow, its baseline, the
    // accepted snapshot its lease record names, an unreferenced one, and
    // an object the pass can't read.
    let shadow =
        json!({ "nonce": "n1", "deleted": false, "value": worker_row("canary-current-3") });
    bucket.put(
        "_organism/state/shop/prod/resources/Api.json",
        &format!("ORGANISM_STATE_V1\n{shadow}"),
    );
    bucket.put(
        "_organism/state-baselines/shop/prod/resources/Api.json",
        &json!({ "deleted": false, "value": worker_row("canary-baseline-4") }).to_string(),
    );
    let snapshot = |canary: &str| {
        json!({
            "values": { "resources/Api.json": { "deleted": false, "value": worker_row(canary) } },
            "cleared": false,
            "legacy_resources": false,
        })
        .to_string()
    };
    bucket.put(
        "_organism/state-journal/shop/prod/root.json",
        &snapshot("canary-current-3"),
    );
    bucket.put(
        "_organism/state-journal/shop/prod/orphan.json",
        &snapshot("canary-orphan-5"),
    );
    bucket.put("_organism/state-journal/shop/prod/garbage.json", "not json");
    bucket.put(
        "_organism/stack-leases/shop/prod.json",
        &json!({ "token": "", "holder": "", "ttlSeconds": 60, "expiresAt": 0, "stateRoot": "root", "nonce": "n" })
            .to_string(),
    );
    let canaries = [
        "canary-raw-1",
        "canary-output-2",
        "canary-current-3",
        "canary-baseline-4",
        "canary-orphan-5",
    ];
    assert_eq!(holding(&bucket, &canaries).len(), 6);

    let mut daemon = harness.daemon_with(&bucket, sealing(&identity));
    let reseal = resealed(&daemon);
    assert_eq!(reseal["unreadable"], 1, "{reseal}");
    assert_eq!(reseal["resealed"], 6, "{reseal}");
    assert_eq!(holding(&bucket, &canaries), Vec::<String>::new());
    assert_eq!(
        bucket
            .get("_organism/state-journal/shop/prod/garbage.json")
            .unwrap(),
        "not json"
    );

    // Every read answers what was written.
    let get = |daemon: &Daemon, path: &str| daemon.request("GET", path, None);
    assert_eq!(
        get(&daemon, &format!("{STAGE}/resources/Legacy")),
        (200, worker_row("canary-raw-1"))
    );
    assert_eq!(
        get(&daemon, &format!("{STAGE}/output")),
        (200, output.clone())
    );
    assert_eq!(
        get(&daemon, "/state/stacks/shop/stages/prod/resources/Api"),
        (200, worker_row("canary-current-3"))
    );

    // The report names each stack and stage, its Apps and its secrets,
    // never a value.
    let token = acquire(&daemon, "prod");
    let (status, body) = daemon.request_with(
        "POST",
        "/apps",
        &[
            (LEASE, &token),
            ("Organism-Stack", "shop"),
            ("Organism-Stage", "prod"),
        ],
        Some(json!({ "name": "storefront" })),
    );
    assert_eq!(status, 201, "{body}\n{}", daemon.logs());
    let reseal = status_of(&daemon);
    assert_eq!(
        reseal["rotate"],
        json!([
            { "stack": "shop", "stage": "dev", "apps": [], "secrets": ["API_KEY", "TOKEN", "token"] },
            { "stack": "shop", "stage": "prod", "apps": ["storefront"], "secrets": ["API_KEY", "TOKEN"] },
        ])
    );
    let json = organismctl(&daemon, &["status", "--json"]);
    assert!(json.contains("\"stateReseal\""), "{json}");
    assert!(json.contains("storefront"), "{json}");
    let text = organismctl(&daemon, &["status"]);
    assert!(
        text.contains("State reseal: done; rotate the secrets of 2 stacks"),
        "{text}"
    );
    for (what, shown) in [
        ("status", status_body(&daemon).to_string()),
        ("json", json),
        ("text", text),
        (
            "report",
            bucket.get("_organism/state-reseal-report.json").unwrap(),
        ),
    ] {
        for canary in canaries {
            assert!(!shown.contains(canary), "{what} shows {canary}");
        }
    }
    assert!(daemon.logs().contains("stack shop stage prod (Apps: none)"));

    // A leased write after the pass lands, and rotating prod's secret
    // clears its entry.
    let (status, body) = put(
        &daemon,
        "/state/stacks/shop/stages/prod/resources/Api",
        &token,
        &worker_row("rotated-6"),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let rotate = status_of(&daemon)["rotate"].clone();
    assert_eq!(rotate.as_array().unwrap().len(), 1, "{rotate}");
    assert_eq!(rotate[0]["stage"], "dev");

    // The next start finds the pass done and keeps the report.
    daemon.stop();
    drop(daemon);
    let daemon = harness.daemon_with(&bucket, sealing(&identity));
    let reseal = resealed(&daemon);
    assert_eq!(reseal["resealed"], 0, "{reseal}");
    assert_eq!(reseal["rotate"].as_array().unwrap().len(), 1, "{reseal}");
    assert!(bucket.get("_organism/state-reseal.json").is_some());
}

#[test]
fn an_interrupted_reseal_finishes_on_the_next_start() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = identity();
    for stack in ["alpha", "beta"] {
        bucket.put(
            &format!("_organism/state/{stack}/dev/resources/Api.json"),
            &legacy(&format!("canary-{stack}")),
        );
    }
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(3),
        ..sealing(&identity)
    };
    // The pass seals alpha, then stalls on beta's object.
    proxy.hold_matching("_organism/state/beta/dev/resources/Api.json");
    let mut daemon = harness.daemon_with(&bucket, config());
    wait_until("alpha to be sealed", RESEAL_TIMEOUT, || {
        holding(&bucket, &["canary-alpha"]).is_empty().then_some(())
    });
    assert_eq!(status_of(&daemon)["state"], "running");
    daemon.kill();
    proxy.release_held();
    // The killed daemon's Bucket lease runs out first.
    std::thread::sleep(Duration::from_secs(4));

    let daemon = harness.daemon_with(&bucket, config());
    let reseal = resealed(&daemon);
    assert_eq!(
        holding(&bucket, &["canary-alpha", "canary-beta"]),
        Vec::<String>::new()
    );
    let stacks: Vec<_> = (reseal["rotate"].as_array().unwrap().iter())
        .map(|rotate| rotate["stack"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(stacks, ["alpha", "beta"]);
}

#[test]
fn a_sealed_value_copied_to_another_state_key_never_opens() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, sealing(&identity()));
    let token = acquire(&daemon, "dev");
    let (status, _) = put(
        &daemon,
        &format!("{STAGE}/resources/Api"),
        &token,
        &worker_row("canary-copied-1"),
    );
    assert_eq!(status, 200);
    // The sealed row as the bucket holds it, from the stage's snapshot.
    let sealed = (bucket.keys("_organism/state-journal/shop/dev").iter())
        .filter_map(|key| serde_json::from_str::<Value>(&bucket.get(key)?).ok())
        .find_map(|snapshot| {
            let value = snapshot["values"]["resources/Api.json"]["value"].clone();
            (!value.is_null()).then_some(value)
        })
        .expect("a snapshot holds the sealed row");
    assert!(sealed.to_string().contains("__organism_sealed__"));

    // Planted, as anyone with bucket access could, under another stack,
    // another stage and another resource of the same stage.
    for (key, path) in [
        (
            "_organism/state/evil/dev/resources/Api.json",
            "/state/stacks/evil/stages/dev/resources/Api",
        ),
        (
            "_organism/state/shop/prod/resources/Api.json",
            "/state/stacks/shop/stages/prod/resources/Api",
        ),
        (
            "_organism/state/shop/dev/resources/Copy.json",
            "/state/stacks/shop/stages/dev/resources/Copy",
        ),
    ] {
        bucket.put(key, &sealed.to_string());
        let (status, body) = daemon.request("GET", path, None);
        assert_eq!(status, 500, "{path}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("sealed for another"),
            "{body}"
        );
        assert!(!body.to_string().contains("canary-copied-1"));
    }
    // Where it was sealed, it still opens.
    assert_eq!(
        daemon.request("GET", &format!("{STAGE}/resources/Api"), None),
        (200, worker_row("canary-copied-1"))
    );
}

fn status_of(daemon: &Daemon) -> Value {
    status_body(daemon)["stateReseal"].clone()
}

fn organismctl(daemon: &Daemon, args: &[&str]) -> String {
    let output = daemon.organismctl(args);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}
