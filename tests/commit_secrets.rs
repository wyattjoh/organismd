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
    let app = json!({ "name": name });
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
        daemon.app_get("shop", "/"),
        (200, "first sk-canary".to_string())
    );

    let second = fetcher(&daemon, "second");
    commit(&daemon, "shop", &second);
    assert_eq!(
        daemon.app_get("shop", "/"),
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
        daemon.app_get("shop", "/"),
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
        daemon.app_get("shop", "/"),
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
    let (status, body) = daemon.app_get("shop", "/");
    assert_eq!(status, 200, "{body}");
    assert!(body.ends_with(" sk-canary"), "{body}");
    assert_eq!(tokens(&bucket, "shop"), (1, 0));
}

#[test]
fn a_commit_that_brokers_secrets_needs_a_broker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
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

/// How a Commit is interrupted after celld published its Deployment but
/// before organismd recorded it in the Registry.
#[derive(Clone, Copy, Debug)]
enum Interruption {
    /// organismd is killed.
    Crash,
    /// organismd loses its Bucket lease and stops.
    LeaseLoss,
    /// The Registry write fails, and organismd carries on.
    RegistryFailure,
}

const LEASE_TTL: Duration = Duration::from_secs(6);
const SKEW_MARGIN: Duration = Duration::from_secs(1);
const REGISTRY_KEY: &str = "_organism/apps/shop";

/// The Version celld serves for `app`, from its pointer in the Prefix.
fn served_version(bucket: &TestBucket, app: &str) -> Option<String> {
    let pointer: Value =
        serde_json::from_str(&bucket.get(&format!("{app}/deploy/current.json"))?).unwrap();
    Some(pointer["version"].as_str().unwrap().to_string())
}

/// Sends a Commit on its own connection, so the test can interrupt the
/// daemon while it runs, and returns the response's status line, if any.
fn send_commit(socket: &std::path::Path, artifact: &str) -> String {
    use std::io::{Read, Write};
    let body = commit_request(artifact).to_string();
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    write!(
        stream,
        "POST /apps/shop/commit HTTP/1.1\r\nHost: organismd\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.lines().next().unwrap_or_default().to_string()
}

fn interrupted_commit(interruption: Interruption, first: bool) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    // A successor must serve the broker at the URL the Deployment carries.
    let listen = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().to_string()
    };
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        secrets_identity: Some(identity.clone()),
        secrets_listen: Some(listen.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    create(&daemon, "shop");
    if !first {
        commit(&daemon, "shop", &fetcher(&daemon, "first"));
    }
    let before = served_version(&bucket, "shop");
    let second = fetcher(&daemon, "second");

    match interruption {
        Interruption::Crash | Interruption::LeaseLoss => proxy.hold_matching(REGISTRY_KEY),
        Interruption::RegistryFailure => proxy.refuse_matching(Some(REGISTRY_KEY)),
    }
    let socket = daemon.socket.clone();
    let committing = std::thread::spawn(move || send_commit(&socket, &second));
    let published = wait_until("celld to publish the Deployment", NODE_TIMEOUT, || {
        served_version(&bucket, "shop").filter(|version| Some(version) != before.as_ref())
    });

    let live = match interruption {
        Interruption::Crash => {
            daemon.kill();
            let _ = committing.join();
            proxy.release_held();
            std::thread::sleep(LEASE_TTL + SKEW_MARGIN);
            harness.daemon_with(&bucket, config())
        }
        Interruption::LeaseLoss => {
            bucket.put(
                "_organism/lease.json",
                r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
            );
            daemon.wait(LEASE_TTL * 2);
            let _ = committing.join();
            proxy.release_held();
            // The other daemon lets go, so a successor takes over at once.
            bucket.put(
                "_organism/lease.json",
                r#"{"holder":"another daemon","expiresAt":0}"#,
            );
            harness.daemon_with(&bucket, config())
        }
        Interruption::RegistryFailure => {
            let status = committing.join().unwrap();
            assert!(status.contains(" 500 "), "{status}\n{}", daemon.logs());
            proxy.refuse_matching(None);
            daemon
        }
    };

    // The published Deployment is served, and its token fetches.
    let mut last = (0, String::new());
    let served = std::time::Instant::now() + NODE_TIMEOUT;
    while last != (200, "second sk-canary".to_string()) {
        assert!(
            std::time::Instant::now() < served,
            "the published Deployment never served: {last:?}\n{}",
            live.logs()
        );
        std::thread::sleep(Duration::from_millis(250));
        // The restored Node may not be listening on its port yet.
        let address = live.app_address("shop");
        if std::net::TcpStream::connect(&address).is_ok() {
            last = harness::http_get(&address, "/");
        }
    }
    // Cleanup keeps the served Deployment's token and revokes the rest.
    let (status, body) = live.request("POST", "/apps/shop/tokens/cleanup", None);
    assert_eq!(status, 200, "{body}\n{}", live.logs());
    assert_eq!(
        live.app_get("shop", "/"),
        (200, "second sk-canary".to_string())
    );
    assert_eq!(tokens(&bucket, "shop"), (1, 0), "{interruption:?}");
    // A restored App adopts the Version celld serves.
    if !matches!(interruption, Interruption::RegistryFailure) {
        let (_, app) = live.request("GET", "/apps/shop", None);
        assert_eq!(app["version"].as_str(), Some(published.as_str()), "{app}");
    }
}

#[test]
fn a_first_commit_interrupted_by_a_crash_keeps_its_served_token() {
    interrupted_commit(Interruption::Crash, true);
}

#[test]
fn a_later_commit_interrupted_by_a_crash_keeps_its_served_token() {
    interrupted_commit(Interruption::Crash, false);
}

#[test]
fn a_first_commit_interrupted_by_a_lost_lease_keeps_its_served_token() {
    interrupted_commit(Interruption::LeaseLoss, true);
}

#[test]
fn a_later_commit_interrupted_by_a_lost_lease_keeps_its_served_token() {
    interrupted_commit(Interruption::LeaseLoss, false);
}

#[test]
fn a_first_commit_whose_registry_write_fails_keeps_its_served_token() {
    interrupted_commit(Interruption::RegistryFailure, true);
}

#[test]
fn a_later_commit_whose_registry_write_fails_keeps_its_served_token() {
    interrupted_commit(Interruption::RegistryFailure, false);
}
