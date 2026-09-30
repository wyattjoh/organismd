//! Commits that broker secrets: each Deployment gets an App token of its own,
//! which organismd issues, records with the Version, and revokes once another
//! Commit's Deployment replaces it. A Worker here fetches its secrets on
//! every request, as a cold isolate does.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, TestBucket, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

fn brokered(harness: &Harness, bucket: &TestBucket) -> Daemon {
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    harness.daemon_with(
        bucket,
        DaemonConfig {
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    )
}

fn create(daemon: &Daemon, name: &str) {
    let app = json!({ "name": name, "hosts": [format!("{name}.test")] });
    let (status, body) = daemon.request("POST", "/apps", Some(app));
    assert_eq!(status, 201, "{body}");
    let (status, body) = daemon.request(
        "PUT",
        &format!("/apps/{name}/secrets"),
        Some(json!({ "API_KEY": "sk-canary" })),
    );
    assert_eq!(status, 200, "{body}");
}

/// A Worker that fetches its secrets from the broker on every request and
/// answers with `label` and the secret, or the broker's refusal.
fn fetcher(daemon: &Daemon, label: &str) -> String {
    let module = format!(
        r#"export default {{
  async fetch(request, env) {{
    const response = await fetch(env.SECRETS_URL, {{ headers: {{ authorization: `Bearer ${{env.SECRETS_TOKEN}}` }} }});
    if (response.status !== 200) return new Response(`{label} refused ${{response.status}}`, {{ status: 500 }});
    return new Response(`{label} ${{(await response.json()).secrets.API_KEY}}`);
  }}
}};"#
    );
    let artifact = json!({
        "module": { "name": "worker.js", "content": module },
        "config": { "compatibility_date": "2026-09-01" },
    });
    let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
    assert_eq!(status, 201, "stage: {body}");
    body["id"].as_str().unwrap().to_string()
}

fn commit_request(artifact: &str) -> Value {
    json!({
        "artifact": artifact,
        "secrets": { "urlVar": "SECRETS_URL", "tokenVar": "SECRETS_TOKEN" },
    })
}

fn commit(daemon: &Daemon, app: &str, artifact: &str) -> Value {
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{app}/commit"),
        Some(commit_request(artifact)),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    body
}

/// How many App tokens of `app` Commits issued, and how many the API did.
fn tokens(bucket: &TestBucket, app: &str) -> (usize, usize) {
    let stored: Value = serde_json::from_str(
        &bucket
            .get(&format!("_organism/secrets/{app}/tokens.json"))
            .unwrap_or_else(|| r#"{"tokens":[]}"#.to_string()),
    )
    .unwrap();
    let all = stored["tokens"].as_array().unwrap();
    let managed = all.iter().filter(|token| token["managed"] == true).count();
    (managed, all.len() - managed)
}

fn issue(daemon: &Daemon, app: &str) -> String {
    let (status, body) = daemon.request("POST", &format!("/apps/{app}/tokens"), None);
    assert_eq!(status, 201, "{body}");
    body["token"].as_str().unwrap().to_string()
}

#[test]
fn each_commit_revokes_the_tokens_of_the_deployments_it_replaced() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket);
    create(&daemon, "shop");
    let manual = issue(&daemon, "shop");

    let first = fetcher(&daemon, "first");
    let body = commit(&daemon, "shop", &first);
    assert_eq!(body["revokePending"], false, "{body}");
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "first sk-canary".to_string())
    );

    let second = fetcher(&daemon, "second");
    commit(&daemon, "shop", &second);
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "second sk-canary".to_string())
    );
    // Only the served Deployment's token is left, and a token issued through
    // the API is never revoked by a Commit.
    assert_eq!(tokens(&bucket, "shop"), (1, 1));
    assert_eq!(
        daemon.broker_request("/apps/shop/secrets", Some(&manual)).0,
        200
    );

    // A cleanup with nothing superseded revokes nothing.
    let (status, body) = daemon.request("POST", "/apps/shop/tokens/cleanup", None);
    assert_eq!((status, body), (200, json!({ "revoked": 0 })));
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "second sk-canary".to_string())
    );

    // There is no way to name a token to keep: a stale or foreign id can't
    // steer a cleanup, and nothing is revoked.
    let (status, _) = daemon.request("DELETE", "/apps/shop/tokens?keep=0123456789abcdef", None);
    assert_eq!(status, 405);
    assert_eq!(tokens(&bucket, "shop"), (1, 1));
}

#[test]
fn a_cleanup_during_a_commit_never_revokes_the_token_it_issued() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket);
    create(&daemon, "shop");
    commit(&daemon, "shop", &fetcher(&daemon, "first"));
    let second = fetcher(&daemon, "second");

    let (committed, cleaned) = std::thread::scope(|scope| {
        let committing = scope
            .spawn(|| daemon.request("POST", "/apps/shop/commit", Some(commit_request(&second))));
        // Clean up once the Commit has issued its token.
        wait_until("the Commit to issue its token", NODE_TIMEOUT, || {
            (tokens(&bucket, "shop").0 == 2).then_some(())
        });
        let cleaned = daemon.request("POST", "/apps/shop/tokens/cleanup", None);
        (committing.join().unwrap(), cleaned)
    });

    assert_eq!(committed.0, 200, "{:?}\n{}", committed.1, daemon.logs());
    assert_eq!(cleaned.0, 200, "{:?}", cleaned.1);
    assert_eq!(
        daemon.ingress("shop.test", "/"),
        (200, "second sk-canary".to_string())
    );
    assert_eq!(tokens(&bucket, "shop"), (1, 0));
}

#[test]
fn competing_commits_and_cleanups_leave_the_served_deployment_its_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket);
    create(&daemon, "shop");
    let artifacts: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|label| fetcher(&daemon, label))
        .collect();
    commit(&daemon, "shop", &artifacts[0]);

    let outcomes = std::thread::scope(|scope| {
        let mut running = Vec::new();
        for artifact in &artifacts[1..] {
            let daemon = &daemon;
            running.push(scope.spawn(move || {
                daemon.request("POST", "/apps/shop/commit", Some(commit_request(artifact)))
            }));
            running.push(
                scope.spawn(move || daemon.request("POST", "/apps/shop/tokens/cleanup", None)),
            );
        }
        running
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    for (status, body) in &outcomes {
        assert_eq!(*status, 200, "{body}\n{}", daemon.logs());
    }

    // Whichever Commit landed last is served, and its token still fetches.
    let (status, body) = daemon.ingress("shop.test", "/");
    assert_eq!(status, 200, "{body}");
    assert!(body.ends_with(" sk-canary"), "{body}");
    assert_eq!(tokens(&bucket, "shop"), (1, 0));
}

#[test]
fn a_commit_that_brokers_secrets_needs_a_broker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "shop", "hosts": ["shop.test"] })),
    );
    assert_eq!(status, 201, "{body}");
    let (status, body) = daemon.request(
        "POST",
        "/artifacts",
        Some(json!({
            "module": { "name": "worker.js", "content": "export default {};" },
            "config": { "compatibility_date": "2026-09-01" },
        })),
    );
    assert_eq!(status, 201, "{body}");
    let artifact = body["id"].as_str().unwrap();
    let (status, body) =
        daemon.request("POST", "/apps/shop/commit", Some(commit_request(artifact)));
    assert_eq!(status, 409, "{body}");
    let (status, _) = daemon.request("POST", "/apps/shop/tokens/cleanup", None);
    assert_eq!(status, 409);
}
