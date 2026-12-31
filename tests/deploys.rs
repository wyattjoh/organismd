//! An App's deploy history: `GET /apps/{name}/deploys` and the document
//! organismd keeps under `_organism/deploys/`.

mod harness;

use std::thread;
use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, Proxy, TestBucket, greeter, now_ms, only_worker, signal,
    wait_until,
};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);
const LEASE_TTL_SECONDS: u64 = 5;

fn document(app: &str) -> String {
    format!("_organism/deploys/{app}.json")
}

/// The needle of the history's writes, and not of its reads.
fn writes(bucket: &TestBucket) -> String {
    format!("PUT /{}/_organism/deploys/", bucket.name)
}

fn proxied(harness: &Harness, bucket: &TestBucket, proxy: &Proxy) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    )
}

fn history(daemon: &Daemon, app: &str) -> Vec<Value> {
    let (status, body) = daemon.request("GET", &format!("/apps/{app}/deploys"), None);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(body["app"], app);
    body["deploys"].as_array().expect("a list").clone()
}

/// Waits until the history's newest entry is the App's generation `generation`.
fn recorded(daemon: &Daemon, app: &str, generation: u64) -> Vec<Value> {
    wait_until("the deploy to be recorded", TIMEOUT, || {
        let deploys = history(daemon, app);
        (deploys.first()?["generation"].as_u64() == Some(generation)).then_some(deploys)
    })
}

fn view(daemon: &Daemon, app: &str) -> Value {
    let (status, body) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Commits `body` and returns the generation it deployed.
fn commit(daemon: &Daemon, app: &str, body: &Value) -> u64 {
    let (status, answer) =
        daemon.request("POST", &format!("/apps/{app}/commit"), Some(body.clone()));
    assert_eq!(status, 200, "{answer}\n{}", daemon.logs());
    view(daemon, app)["instances"][0]["generation"]
        .as_u64()
        .expect("a generation")
}

fn with_vars(body: &Value, value: &str) -> Value {
    let mut body = body.clone();
    body["vars"] = json!({ "PLAINVAR": value });
    body
}

/// Commits something new and waits for its entry. Entries are written in
/// order, so whatever was to be recorded before it is in the history too.
fn sentinel(daemon: &Daemon, app: &str, body: &Value) -> Vec<Value> {
    let generation = commit(
        daemon,
        app,
        &with_vars(body, &format!("sentinel-{}", now_ms())),
    );
    recorded(daemon, app, generation)
}

fn scripts(entry: &Value) -> Vec<(String, String)> {
    (entry["workers"].as_array().unwrap().iter())
        .map(|worker| {
            (
                worker["script"].as_str().unwrap().to_string(),
                worker["artifact"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn a_deploy_records_its_workers_stack_and_changes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let (status, lease) = daemon.request(
        "POST",
        "/state/stacks/shop/stages/prod/lease",
        Some(json!({ "holder": "a deploy", "ttlSeconds": 60 })),
    );
    assert_eq!(status, 201, "{lease}");
    let (status, body) = daemon.request_with(
        "POST",
        "/apps",
        &[
            ("Organism-Stack-Lease", lease["token"].as_str().unwrap()),
            ("Organism-Stack", "shop"),
            ("Organism-Stage", "prod"),
        ],
        Some(json!({ "name": "shop" })),
    );
    assert_eq!(status, 201, "{body}");
    assert!(history(&daemon, "shop").is_empty());
    assert_eq!(view(&daemon, "shop")["lastDeployGeneration"], Value::Null);
    let (status, _) = daemon.request("GET", "/apps/absent/deploys", None);
    assert_eq!(status, 404);

    let api = daemon.stage(greeter("api v1"));
    let other = daemon.stage(greeter("other"));
    let both = json!({
        "defaultScript": "api",
        "workers": [
            { "artifact": other, "script": "other" },
            { "artifact": api, "script": "api" },
        ],
    });
    let before = now_ms();
    let first = commit(&daemon, "shop", &both);
    let deploys = recorded(&daemon, "shop", first);
    let entry = &deploys[0];
    let time = entry["time"].as_u64().unwrap();
    assert!((before..=now_ms()).contains(&time), "{entry}");
    assert_eq!(entry["version"], view(&daemon, "shop")["version"]);
    assert_eq!(entry["stack"], "shop");
    assert_eq!(entry["stage"], "prod");
    assert_eq!(
        entry["workers"],
        json!([
            { "script": "other", "role": "member", "artifact": other },
            { "script": "api", "role": "primary", "artifact": api },
        ])
    );
    assert_eq!(entry["changed"], json!(["api", "other"]));
    assert_eq!(entry.get("recovered"), None);
    wait_until("the App to report it", TIMEOUT, || {
        (view(&daemon, "shop")["lastDeployGeneration"].as_u64() == Some(first)).then_some(())
    });

    // A changed Artifact, then a removed Worker.
    let api2 = daemon.stage(greeter("api v2"));
    let mut next = both.clone();
    next["workers"][1]["artifact"] = json!(api2);
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &next));
    assert_eq!(deploys[0]["changed"], json!(["api"]));
    let alone = only_worker("api", &api2);
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &alone));
    assert_eq!(deploys[0]["changed"], json!(["other"]));
    assert_eq!(scripts(&deploys[0]), [("api".to_string(), api2.clone())]);
    assert_eq!(deploys.len(), 3);
}

#[test]
fn only_a_commit_that_changes_something_is_recorded() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = age::x25519::Identity::generate();
    let config = || DaemonConfig {
        secrets_identity: Some(identity.to_string().expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let plain = only_worker("shop", &artifact);
    let first = commit(&daemon, "shop", &plain);
    recorded(&daemon, "shop", first);
    commit(&daemon, "shop", &plain);
    assert_eq!(sentinel(&daemon, "shop", &plain).len(), 2);

    let vars = with_vars(&plain, "one");
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &vars));
    assert_eq!(deploys[0]["changed"], json!([]));
    assert_eq!(deploys.len(), 3);

    let secrets = |text: &str| {
        let mut body = vars.clone();
        body["secrets"] = json!({ "shop": { "TOKEN": { "type": "secret_text", "text": text } } });
        body
    };
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &secrets("a")));
    assert_eq!((deploys.len(), &deploys[0]["changed"]), (4, &json!([])));
    commit(&daemon, "shop", &secrets("a"));
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &secrets("b")));
    assert_eq!((deploys.len(), &deploys[0]["changed"]), (5, &json!([])));

    // A settings PATCH, a crash restart and a restart add nothing.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!(status, 200, "{body}");
    let pid = wait_until("the Instance", TIMEOUT, || {
        view(&daemon, "shop")["instances"][0]["pid"].as_u64()
    });
    signal(pid as u32, libc::SIGKILL);
    wait_until("the Instance to restart", TIMEOUT, || {
        let instance = view(&daemon, "shop")["instances"][0].clone();
        (instance["pid"].as_u64() != Some(pid) && instance["ready"] == true).then_some(())
    });
    assert_eq!(history(&daemon, "shop").len(), 5);
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    wait_until("the history to be read", TIMEOUT, || {
        view(&daemon, "shop")["lastDeployGeneration"].as_u64()
    });
    assert_eq!(sentinel(&daemon, "shop", &plain).len(), 6);
}

#[test]
fn the_history_keeps_the_newest_fifty() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let plain = only_worker("shop", &artifact);
    recorded(&daemon, "shop", commit(&daemon, "shop", &plain));

    let mut stored: Value = serde_json::from_str(&bucket.get(&document("shop")).unwrap()).unwrap();
    let entry = stored["entries"][0].clone();
    stored["entries"] = (0..50)
        .map(|index| {
            let mut entry = entry.clone();
            entry["generation"] = json!(1000 - index);
            entry
        })
        .collect();
    bucket.put(&document("shop"), &stored.to_string());

    let deploys = sentinel(&daemon, "shop", &plain);
    assert_eq!(deploys.len(), 50);
    assert_eq!(deploys[1]["generation"], 1000);
    assert_eq!(deploys[49]["generation"], 952);
}

#[test]
fn a_document_of_a_newer_format_is_left_alone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let newer = json!({ "format": 2, "something": "else" }).to_string();
    bucket.put(&document("shop"), &newer);
    commit(&daemon, "shop", &only_worker("shop", &artifact));
    wait_until("the writer to say so", TIMEOUT, || {
        daemon.logs().contains("newer format").then_some(())
    });
    assert_eq!(bucket.get(&document("shop")).unwrap(), newer);
    let (status, body) = daemon.request("GET", "/apps/shop/deploys", None);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("newer format"),
        "{body}"
    );
}

#[test]
fn a_refused_write_is_retried_without_delaying_the_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let plain = only_worker("shop", &artifact);
    proxy.refuse_matching(Some(&writes(&bucket)));
    let started = Instant::now();
    let first = commit(&daemon, "shop", &plain);
    assert!(started.elapsed() < Duration::from_secs(30));
    wait_until("a refused write", TIMEOUT, || {
        (proxy.refused_matches() > 0).then_some(())
    });
    assert!(history(&daemon, "shop").is_empty());
    proxy.refuse_matching(None);
    recorded(&daemon, "shop", first);
    assert_eq!(sentinel(&daemon, "shop", &plain).len(), 2);
}

#[test]
fn a_write_whose_answer_was_lost_is_not_repeated() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let plain = only_worker("shop", &artifact);
    proxy.hold_first_response_matching(&writes(&bucket));
    let first = commit(&daemon, "shop", &plain);
    wait_until("the write's answer", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    proxy.drop_held_response();
    recorded(&daemon, "shop", first);
    let deploys = sentinel(&daemon, "shop", &plain);
    assert_eq!(deploys.len(), 2, "{deploys:?}");
}

#[test]
fn a_deploy_lost_with_organismd_is_recovered() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(LEASE_TTL_SECONDS),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let v1 = daemon.stage(greeter("v1"));
    let v2 = daemon.stage(greeter("v2"));
    recorded(
        &daemon,
        "shop",
        commit(&daemon, "shop", &only_worker("shop", &v1)),
    );
    proxy.hold_matching(&writes(&bucket));
    let mut sourced = only_worker("shop", &v2);
    sourced["source"] = json!({ "commit": "a".repeat(40) });
    let second = commit(&daemon, "shop", &sourced);
    wait_until("the held write", TIMEOUT, || proxy.holding().then_some(()));
    daemon.kill();
    proxy.release_held();
    // The killed daemon's Bucket lease must lapse, and with it the clock-skew
    // margin, a sixth of the next daemon's own TTL: 5 s by default.
    thread::sleep(Duration::from_secs(LEASE_TTL_SECONDS + 5 + 1));

    let before = now_ms();
    // On the default TTL, so that no renewal is in flight when it stops.
    let mut daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    let deploys = recorded(&daemon, "shop", second);
    assert_eq!(deploys.len(), 2);
    assert_eq!(deploys[0]["recovered"], true);
    assert_eq!(deploys[0].get("source"), None);
    assert_eq!(deploys[0]["changed"], json!(["shop"]));
    assert_eq!(scripts(&deploys[0]), [("shop".to_string(), v2)]);
    assert!(deploys[0]["time"].as_u64().unwrap() >= before);

    daemon.stop();
    let daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    let plain = only_worker("shop", &v1);
    assert_eq!(sentinel(&daemon, "shop", &plain).len(), 3);
}

#[test]
fn deleting_an_app_removes_its_history() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let artifact = daemon.stage(greeter("v1"));
    for name in ["clean", "retried"] {
        daemon.create_app(name);
        let generation = commit(&daemon, name, &only_worker(name, &artifact));
        recorded(&daemon, name, generation);
        assert!(bucket.get(&document(name)).is_some());
    }
    let (status, body) = daemon.request("DELETE", "/apps/clean", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(bucket.get(&document("clean")), None);

    proxy.refuse_matching(Some("_organism/deploys/retried"));
    let (status, body) = daemon.request("DELETE", "/apps/retried", None);
    assert_eq!(status, 500, "{body}");
    assert!(bucket.get(&document("retried")).is_some());
    proxy.refuse_matching(None);
    wait_until("the retried cleanup", TIMEOUT, || {
        (daemon.request("GET", "/apps/retried", None).0 == 404).then_some(())
    });
    assert_eq!(bucket.get(&document("retried")), None);
}

#[test]
fn a_late_write_never_shows_on_a_recreated_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let plain = only_worker("shop", &artifact);
    proxy.hold_first_matching(&writes(&bucket));
    commit(&daemon, "shop", &plain);
    wait_until("the held write", TIMEOUT, || proxy.holding().then_some(()));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    daemon.create_app("shop");

    let answered = proxy.forwarded_answers();
    proxy.forward_held();
    wait_until("the late write to be answered", TIMEOUT, || {
        (proxy.forwarded_answers() > answered).then_some(())
    });
    assert!(bucket.get(&document("shop")).is_some(), "it landed");
    assert!(history(&daemon, "shop").is_empty());
    let generation = commit(&daemon, "shop", &plain);
    assert_eq!(recorded(&daemon, "shop", generation).len(), 1);
}

fn with_source(body: &Value, source: Value) -> Value {
    let mut body = body.clone();
    body["source"] = source;
    body
}

#[test]
fn an_entry_keeps_the_source_the_deploy_named() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let plain = only_worker("shop", &daemon.stage(greeter("v1")));
    let source = json!({
        "commit": "a".repeat(40),
        "repository": "https://git.example.test:8443/owner/repo",
    });
    let body = with_source(&plain, source.clone());
    let first = commit(&daemon, "shop", &body);
    let deploys = recorded(&daemon, "shop", first);
    assert_eq!(deploys[0]["source"], source);
    let version = view(&daemon, "shop")["version"].clone();

    // Another source alone changes neither the Version nor the history.
    let other = json!({ "commit": "b".repeat(64) });
    commit(&daemon, "shop", &with_source(&plain, other.clone()));
    assert_eq!(view(&daemon, "shop")["version"], version);
    let deploys = sentinel(&daemon, "shop", &plain);
    assert_eq!(deploys.len(), 2);
    assert_eq!(deploys[1]["source"], source);
    assert_eq!(deploys[0].get("source"), None);

    // A commit without a remote.
    let changed = with_source(&with_vars(&plain, "local"), other.clone());
    let deploys = recorded(&daemon, "shop", commit(&daemon, "shop", &changed));
    assert_eq!(deploys[0]["source"], other);
}

#[test]
fn a_malformed_source_is_refused_without_repeating_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let plain = only_worker("shop", &daemon.stage(greeter("v1")));
    let good = "a".repeat(40);
    let refused = |source: Value, field: &str, value: &str| {
        let (status, body) = daemon.request(
            "POST",
            "/apps/shop/commit",
            Some(with_source(&plain, source.clone())),
        );
        assert_eq!(status, 400, "{source}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains(field), "{source}: {error}");
        assert!(!error.contains(value), "{source}: {error}");
    };
    for commit in [
        "a".repeat(39),
        "a".repeat(41),
        "a".repeat(63),
        "A".repeat(40),
        "g".repeat(40),
    ] {
        refused(json!({ "commit": commit }), "source.commit", &commit);
    }
    let long = format!("https://example.test/{}", "a".repeat(2048));
    for repository in [
        "http://example.test/owner/repo",
        "git@example.test:owner/repo",
        "https://",
        "https:///owner/repo",
        "https://token-value@example.test/owner/repo",
        "https://user:token-value@example.test/owner/repo",
        "https://@example.test/owner/repo",
        "https://example.test/owner/repo?token=token-value",
        "https://example.test/owner/repo#token-value",
        "https://example.test\\@other.test/repo",
        "https://exa mple.test/repo",
        long.as_str(),
    ] {
        refused(
            json!({ "commit": good, "repository": repository }),
            "source.repository",
            repository,
        );
    }
    // A shape serde refuses is answered without naming any value.
    for source in [
        json!({ "commit": 7 }),
        json!({ "repository": "https://token-value@example.test/r" }),
        json!({ "commit": good, "token-value": "token-value" }),
        json!("token-value"),
    ] {
        refused(source, "invalid Commit request body", "token-value");
    }
    assert_eq!(view(&daemon, "shop")["version"], Value::Null);
}

const ACCESS_POLICY: &str =
    r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"#;

#[test]
fn the_history_holds_no_var_access_program_or_secret() {
    if !harness::landlock_abi().is_some_and(|abi| abi >= 9) {
        assert_ne!(
            std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref(),
            Ok("1")
        );
        println!("SKIPPED: Landlock ABI 9 or higher is required");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = age::x25519::Identity::generate();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            secrets_identity: Some(identity.to_string().expose_secret().to_owned()),
            sandbox: Some("landlock".into()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let artifact = daemon.stage(greeter("v1"));
    let digest = "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e";
    let body = json!({
        "defaultScript": "shop",
        "vars": { "PLAINVARNAME": "plain-var-value" },
        "secrets": { "shop": { "SECRETNAME": { "type": "secret_text", "text": "secret-value" } } },
        "workers": [{
            "artifact": artifact, "script": "shop",
            "access": { "version": 1, "policyCount": 1, "requiresCaps": true,
                "digest": digest, "policy": ACCESS_POLICY },
        }],
    });
    let generation = commit(&daemon, "shop", &body);
    let answer = json!(recorded(&daemon, "shop", generation)).to_string();
    let stored = bucket.get(&document("shop")).unwrap();
    // A failure says what leaked and where, never the text itself.
    for (place, text) in [("answer", &answer), ("document", &stored)] {
        for (what, needle) in [
            ("a var's name", "PLAINVARNAME"),
            ("a var's value", "plain-var-value"),
            ("a secret's name", "SECRETNAME"),
            ("a secret's value", "secret-value"),
            ("an Access rule", "everyone"),
            ("an Access policy", "policies"),
            ("an Access digest", digest),
        ] {
            assert!(!text.contains(needle), "the {place} holds {what}");
        }
    }
}
