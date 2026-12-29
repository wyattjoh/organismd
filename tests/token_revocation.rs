//! What becomes of a stored API token's unfinished requests and Stack leases
//! once it is revoked or expires (ADR 0016).

mod harness;

use std::io::Read as _;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, Proxy, TestBucket, greeter, only_worker, wait_until};
use serde_json::{Value, json};

/// The break-glass admin token in organismd's environment.
const ADMIN: &str = "a-break-glass-admin-token-long-enough";
const LEASE_PATH: &str = "/state/stacks/Shop/stages/prod/lease";
const RESOURCE: &str = "/state/stacks/Shop/stages/prod/resources/db";
const LEASE_RECORD: &str = "_organism/stack-leases/Shop/prod.json";
/// How long a request is given to reach a held bucket request.
const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

fn config(endpoint: Option<String>) -> DaemonConfig {
    let identity = age::x25519::Identity::generate();
    DaemonConfig {
        endpoint,
        api_token: Some(ADMIN.to_string()),
        secrets_identity: Some(identity.to_string().expose_secret().to_string()),
        ..DaemonConfig::default()
    }
}

fn proxied(harness: &Harness, bucket: &TestBucket, proxy: &Proxy) -> Daemon {
    harness.daemon_with(bucket, config(Some(proxy.endpoint.clone())))
}

/// A stored API token.
struct Token {
    id: String,
    value: String,
}

fn mint(daemon: &Daemon, body: Value) -> Token {
    let (status, minted) = daemon.request("POST", "/api-tokens", Some(body));
    assert_eq!(status, 201, "{minted}");
    Token {
        id: minted["id"].as_str().unwrap().to_string(),
        value: minted["token"].as_str().unwrap().to_string(),
    }
}

fn admin(daemon: &Daemon, name: &str) -> Token {
    mint(daemon, json!({ "name": name, "role": "admin" }))
}

/// A deploy token of stack `Shop`'s `prod` stage.
fn deploy(daemon: &Daemon, name: &str, expires_at: Option<u64>) -> Token {
    let scope = json!({ "stack": "Shop", "stages": ["prod"], "allow": ["create"] });
    let body = json!({ "name": name, "role": "deploy", "scope": scope, "expiresAt": expires_at });
    mint(daemon, body)
}

fn revoke(daemon: &Daemon, token: &Token) {
    let (status, body) = daemon.request("DELETE", &format!("/api-tokens/{}", token.id), None);
    assert_eq!(status, 204, "revoke: {body}");
}

fn token_names(daemon: &Daemon) -> Vec<String> {
    let (status, listed) = daemon.request("GET", "/api-tokens", None);
    assert_eq!(status, 200, "{listed}");
    (listed.as_array().unwrap().iter())
        .map(|token| token["name"].as_str().unwrap().to_string())
        .collect()
}

/// Asks for `Shop`/`prod`'s Stack lease for an hour.
fn acquire(daemon: &Daemon, bearer: &str) -> (u16, Value) {
    daemon.remote_request(
        "POST",
        LEASE_PATH,
        Some(bearer),
        Some(json!({ "holder": "a test deploy", "ttlSeconds": 3600 })),
    )
}

fn take(daemon: &Daemon, bearer: &str) -> String {
    let (status, body) = acquire(daemon, bearer);
    assert_eq!(status, 201, "acquire: {body}");
    body["token"].as_str().unwrap().to_string()
}

/// The headers that present the lease `lease` of `Shop`/`prod`.
fn presenting(lease: &str) -> [(&str, &str); 3] {
    [
        ("Organism-Stack-Lease", lease),
        ("Organism-Stack", "Shop"),
        ("Organism-Stage", "prod"),
    ]
}

fn leased(
    daemon: &Daemon,
    bearer: &str,
    lease: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    daemon.remote_request_with(method, path, Some(bearer), &presenting(lease), body)
}

fn version(daemon: &Daemon) -> Value {
    daemon.request("GET", "/apps/shop", None).1["version"].clone()
}

fn resource(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", RESOURCE, None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Makes the lease record as organismd wrote it before leases named their
/// token.
fn forget_api_token(bucket: &TestBucket) {
    let mut record: Value = serde_json::from_str(&bucket.get(LEASE_RECORD).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("apiToken");
    bucket.put(LEASE_RECORD, &record.to_string());
}

fn wait_held(proxy: &Proxy) {
    wait_until("a held bucket request", HOLD_TIMEOUT, || {
        proxy.holding().then_some(())
    });
}

/// Sends a request whose write of `object` the bucket accepts, and
/// disconnects before organismd hears of it.
fn abandon(
    daemon: &Daemon,
    proxy: &Proxy,
    object: &str,
    (method, path): (&str, &str),
    bearer: &str,
    headers: &[(&str, &str)],
    body: Value,
) {
    proxy.hold_first_response_matching(&format!("PUT /{object}"));
    let client = daemon.send_remote_request(method, path, bearer, headers, body);
    wait_response_held(proxy);
    drop(client);
    // Until organismd has seen the client go.
    thread::sleep(Duration::from_secs(1));
    proxy.forward_held_response();
}

fn wait_response_held(proxy: &Proxy) {
    wait_until("a held bucket response", HOLD_TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis() as u64
}

#[test]
fn a_request_held_open_across_revocation_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config(None));
    let laptop = admin(&daemon, "laptop");
    let kept = admin(&daemon, "kept");
    let shop = deploy(&daemon, "shop-ci", None);
    let lease = take(&daemon, &shop.value);
    let created = json!({ "name": "shop" });
    let (status, body) = leased(&daemon, &shop.value, &lease, "POST", "/apps", Some(created));
    assert_eq!(status, 201, "{body}");
    let artifact = daemon.stage(greeter("held"));
    let commit = || only_worker("shop", &artifact);
    let minting = |name: &str| json!({ "name": name, "role": "admin" });

    let hold = |token: &Token, method, path, body| {
        daemon.hold_remote_request(method, path, &token.value, &[], body)
    };
    let hold_leased = |method, path, body| {
        daemon.hold_remote_request(method, path, &shop.value, &presenting(&lease), body)
    };
    let held = [
        (
            "mint",
            hold(&laptop, "POST", "/api-tokens", minting("late")),
        ),
        (
            "admin Commit",
            hold(&laptop, "POST", "/apps/shop/commit", commit()),
        ),
        (
            "admin create",
            hold(&laptop, "POST", "/apps", json!({ "name": "late" })),
        ),
        (
            "leased Commit",
            hold_leased("POST", "/apps/shop/commit", commit()),
        ),
        (
            "State write",
            hold_leased("PUT", RESOURCE, json!({ "late": true })),
        ),
    ];
    let allowed = hold(&kept, "POST", "/api-tokens", minting("allowed"));
    revoke(&daemon, &laptop);
    revoke(&daemon, &shop);

    let answers = held.map(|(what, request)| (what, request.finish()));
    let (status, body) = allowed.finish();
    assert_eq!(status, 201, "another token's request goes on: {body}");
    for (what, (status, body)) in answers {
        assert_eq!(status, 401, "{what}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("revoked"),
            "{body}"
        );
    }
    assert_eq!(token_names(&daemon), ["allowed", "kept"]);
    assert_eq!(version(&daemon), Value::Null);
    assert_eq!(resource(&daemon), Value::Null);
    assert_eq!(daemon.request("GET", "/apps/late", None).0, 404);
}

/// A daemon whose App `shop` runs a Worker with the KV namespace `cache` and
/// the R2 bucket `photos`.
fn storing(harness: &Harness, bucket: &TestBucket) -> Daemon {
    let daemon = harness.daemon_with(bucket, config(None));
    daemon.create_app("shop");
    let mut artifact = greeter("stored");
    artifact["config"]["kv_namespaces"] = json!([{ "binding": "CACHE", "id": "cache" }]);
    artifact["config"]["r2_buckets"] = json!([{ "binding": "PHOTOS", "bucket_name": "photos" }]);
    daemon.commit_artifact("shop", artifact);
    daemon
}

#[test]
fn an_operator_upload_cut_short_leaves_the_instance_running() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = storing(&harness, &bucket);
    let pid = || daemon.request("GET", "/apps/shop", None).1["instances"][0]["pid"].clone();
    let serving = pid();
    assert!(serving.is_u64(), "{serving}");
    let laptop = admin(&daemon, "laptop");
    let kept = admin(&daemon, "kept");
    let key = "/apps/shop/kv/cache/keys/late";
    let hold =
        |token: &Token| daemon.hold_remote_request("PUT", key, &token.value, &[], json!("late"));
    // The App takes one Operator request at a time, so this waits for the
    // upload before it to end.
    let read = || {
        wait_until("the upload to end", HOLD_TIMEOUT, || {
            let (status, _) = daemon.request("GET", key, None);
            (status != 409).then_some(status)
        })
    };

    let revoked = hold(&laptop);
    revoke(&daemon, &laptop);
    assert_eq!(read(), 404, "{}", daemon.logs());
    assert_eq!(pid(), serving, "after a revocation");
    let (status, body) = revoked.finish();
    assert_eq!(status, 401, "{body}");

    drop(hold(&kept));
    assert_eq!(read(), 404, "{}", daemon.logs());
    assert_eq!(pid(), serving, "after a disconnect");

    let (status, body) = hold(&kept).finish();
    assert_eq!(status, 204, "{body}");
    assert_eq!(read(), 200);
}

#[test]
fn an_operator_read_ends_with_its_token() {
    // Far more than the sockets between the store and the client hold.
    const VALUE: usize = 32 * 1024 * 1024;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = storing(&harness, &bucket);
    let laptop = admin(&daemon, "laptop");
    let kept = admin(&daemon, "kept");
    let key = "/apps/shop/r2/photos/objects/large";
    let (status, body) = daemon.request_bytes("PUT", key, &vec![b'x'; VALUE]);
    assert_eq!(status, 200, "{body}");

    // Reads the value's first bytes, then the rest after `meanwhile`.
    let read = |token: &Token, meanwhile: &dyn Fn()| {
        let mut reply = daemon.send_remote_request("GET", key, &token.value, &[], Value::Null);
        reply.set_read_timeout(Some(HOLD_TIMEOUT)).unwrap();
        let mut start = [0; 1024];
        reply.read_exact(&mut start).unwrap();
        assert!(start.starts_with(b"HTTP/1.1 200"));
        meanwhile();
        let mut rest = Vec::new();
        // A reply cut short may end in a reset.
        let _ = reply.read_to_end(&mut rest);
        rest.len()
    };
    assert!(read(&kept, &|| {}) >= VALUE - 1024);
    let rest = read(&laptop, &|| revoke(&daemon, &laptop));
    assert!(
        rest < VALUE - 1024,
        "{rest} bytes came after the revocation"
    );
    // It lets the App's next Operator request in.
    assert!(read(&kept, &|| {}) >= VALUE - 1024);
}

#[test]
fn a_mint_waiting_behind_its_own_tokens_revocation_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let laptop = admin(&daemon, "laptop");

    proxy.hold_first_matching(&format!("PUT /{}/_organism/api-tokens.json", bucket.name));
    let (status, body) = thread::scope(|scope| {
        let revoking = scope.spawn(|| revoke(&daemon, &laptop));
        wait_held(&proxy);
        let minting = scope.spawn(|| {
            let late = json!({ "name": "late", "role": "admin" });
            daemon.remote_request("POST", "/api-tokens", Some(&laptop.value), Some(late))
        });
        // Until the mint waits for the write of the revocation.
        thread::sleep(Duration::from_secs(1));
        proxy.forward_held();
        revoking.join().unwrap();
        minting.join().unwrap()
    });
    assert_eq!(status, 401, "{body}");
    assert!(token_names(&daemon).is_empty());
}

/// Whether the Commit presents a Stack lease or, as an admin's, none.
fn an_unfinished_commit_is_refused(under_a_lease: bool) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let shop = deploy(&daemon, "shop-ci", None);
    let lease = take(&daemon, &shop.value);
    let created = json!({ "name": "shop" });
    let (status, body) = leased(&daemon, &shop.value, &lease, "POST", "/apps", Some(created));
    assert_eq!(status, 201, "{body}");
    let artifact = daemon.stage(greeter("late"));
    let token = match under_a_lease {
        true => shop,
        false => admin(&daemon, "laptop"),
    };

    // Its body is read and its Artifact asked for when the token goes.
    proxy.hold_first_matching(&format!("_organism/artifacts/{artifact}"));
    let (status, body) = thread::scope(|scope| {
        let committing = scope.spawn(|| {
            let body = Some(only_worker("shop", &artifact));
            let path = "/apps/shop/commit";
            match under_a_lease {
                true => leased(&daemon, &token.value, &lease, "POST", path, body),
                false => daemon.remote_request("POST", path, Some(&token.value), body),
            }
        });
        wait_held(&proxy);
        revoke(&daemon, &token);
        proxy.forward_held();
        committing.join().unwrap()
    });
    assert_eq!(status, 409, "{body}\n{}", daemon.logs());
    assert_eq!(version(&daemon), Value::Null);

    // The operator's own Commit follows it.
    daemon.commit("shop", &artifact);
}

#[test]
fn an_unfinished_leased_commit_is_refused_once_its_token_is_revoked() {
    an_unfinished_commit_is_refused(true);
}

#[test]
fn an_unfinished_admin_commit_is_refused_once_its_token_is_revoked() {
    an_unfinished_commit_is_refused(false);
}

#[test]
fn revoking_a_token_ends_the_stack_leases_it_took() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, config(None));
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    let bystander = deploy(&daemon, "bystander", None);
    let lease = take(&daemon, &leaked.value);
    let write = json!({ "by": "leaked" });
    let (status, body) = leased(
        &daemon,
        &leaked.value,
        &lease,
        "PUT",
        RESOURCE,
        Some(write.clone()),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(acquire(&daemon, &next.value).0, 409);
    revoke(&daemon, &bystander);
    assert_eq!(acquire(&daemon, &next.value).0, 409, "not its lease");

    // A daemon that hasn't read the lease yet ends it too.
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config(None));
    revoke(&daemon, &leaked);
    let successor = take(&daemon, &next.value);
    // The ended lease's token is nobody's, whoever presents it.
    for (method, path) in [("PUT", LEASE_PATH), ("DELETE", RESOURCE)] {
        let (status, body) = leased(&daemon, ADMIN, &lease, method, path, None);
        assert_eq!(status, 409, "{method} {path}: {body}");
    }
    let (status, body) = leased(&daemon, &next.value, &successor, "PUT", LEASE_PATH, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(resource(&daemon), write, "accepted State stays");
}

#[test]
fn a_revocation_whose_leases_could_not_be_ended_is_finished_by_another() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    take(&daemon, &leaked.value);

    let path = format!("/api-tokens/{}", leaked.id);
    proxy.refuse_matching(Some(&format!("PUT /{}/{LEASE_RECORD}", bucket.name)));
    let (status, body) = daemon.request("DELETE", &path, None);
    assert_eq!(status, 500, "{body}");
    assert_eq!(
        acquire(&daemon, &leaked.value).0,
        401,
        "revoked all the same"
    );
    proxy.refuse_matching(None);
    assert_eq!(acquire(&daemon, &next.value).0, 409);
    let (status, body) = daemon.request("DELETE", &path, None);
    assert_eq!(status, 204, "{body}");
    take(&daemon, &next.value);
    assert_eq!(daemon.request("DELETE", &path, None).0, 404);
}

#[test]
fn a_revocation_cut_short_by_a_crash_is_finished_at_the_next_start() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        lease_ttl_seconds: Some(3),
        ..config(Some(proxy.endpoint.clone()))
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    let keeper = admin(&daemon, "keeper");
    take(&daemon, &leaked.value);
    // Leases that outlive the restart: one of a stored token, and one that
    // names none.
    let others = [("staging", keeper.value.as_str()), ("dev", ADMIN)];
    let acquire_other = |daemon: &Daemon, stage: &str, bearer: &str| {
        let path = format!("/state/stacks/Shop/stages/{stage}/lease");
        let hour = json!({ "ttlSeconds": 3600 });
        daemon
            .remote_request("POST", &path, Some(bearer), Some(hour))
            .0
    };
    for (stage, bearer) in others {
        assert_eq!(acquire_other(&daemon, stage, bearer), 201);
    }

    // organismd dies between dropping the token and ending its lease.
    let lease_write = format!("PUT /{}/{LEASE_RECORD}", bucket.name);
    proxy.hold_matching(&lease_write);
    let path = format!("/api-tokens/{}", leaked.id);
    let _revoking = daemon.send_remote_request("DELETE", &path, ADMIN, &[], Value::Null);
    wait_held(&proxy);
    daemon.kill();
    proxy.release_held();
    // The killed daemon's Bucket lease runs out first.
    thread::sleep(Duration::from_secs(4));

    // Failing to end it again doesn't keep organismd from starting.
    proxy.refuse_matching(Some(&lease_write));
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.wait_for_log(
        "could not end the Stack leases of revoked API tokens",
        HOLD_TIMEOUT,
    );
    assert_eq!(acquire(&daemon, &leaked.value).0, 401, "revoked");
    assert_eq!(acquire(&daemon, &next.value).0, 409);
    daemon.stop();
    proxy.refuse_matching(None);

    let daemon = harness.daemon_with(&bucket, config());
    wait_until("the revoked token's lease to end", HOLD_TIMEOUT, || {
        (acquire(&daemon, &next.value).0 == 201).then_some(())
    });
    for (stage, _) in others {
        assert_eq!(
            acquire_other(&daemon, stage, ADMIN),
            409,
            "{stage} is still leased"
        );
    }
}

#[test]
fn a_stack_lease_ends_when_its_token_expires() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config(None));
    let expires_at = now_ms() + 5_000;
    let expiring = deploy(&daemon, "expiring", Some(expires_at));
    let next = deploy(&daemon, "next", None);
    let (status, body) = acquire(&daemon, &expiring.value);
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["expiresAt"], expires_at);
    let lease = body["token"].as_str().unwrap();
    // Whoever renews it, it is still the token's.
    for bearer in [&expiring.value, &next.value] {
        let (status, body) = leased(&daemon, bearer, lease, "PUT", LEASE_PATH, None);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["expiresAt"], expires_at);
    }
    assert_eq!(acquire(&daemon, &next.value).0, 409);
    thread::sleep(Duration::from_millis(
        expires_at.saturating_sub(now_ms()) + 100,
    ));
    take(&daemon, &next.value);
}

#[test]
fn a_stack_lease_recorded_without_its_token_still_works() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, config(None));
    let shop = deploy(&daemon, "shop-ci", None);
    let next = deploy(&daemon, "next", None);
    let lease = take(&daemon, &shop.value);
    daemon.stop();
    forget_api_token(&bucket);

    let daemon = harness.daemon_with(&bucket, config(None));
    let value = json!({ "kept": true });
    let (status, body) = leased(
        &daemon,
        &shop.value,
        &lease,
        "PUT",
        RESOURCE,
        Some(value.clone()),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(acquire(&daemon, &next.value).0, 409);
    // The first renewal records whose it is, so a revocation ends it.
    let (status, body) = leased(&daemon, &shop.value, &lease, "PUT", LEASE_PATH, None);
    assert_eq!(status, 200, "{body}");
    revoke(&daemon, &shop);
    let successor = take(&daemon, &next.value);
    let (status, body) = leased(&daemon, &next.value, &successor, "DELETE", LEASE_PATH, None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(resource(&daemon), value);
}

/// A State write past its lease check when its token goes is refused, also
/// under a lease another token took, which lives on.
#[test]
fn an_unfinished_state_write_is_refused_once_its_token_is_revoked() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let taker = deploy(&daemon, "taker", None);
    let lease = take(&daemon, &taker.value);

    let write_across_revocation = |token: &Token| {
        proxy.hold_first_matching(&format!(
            "PUT /{}/_organism/state-journal/Shop/prod/",
            bucket.name
        ));
        thread::scope(|scope| {
            let writing = scope.spawn(|| {
                let late = Some(json!({ "late": true }));
                leased(&daemon, &token.value, &lease, "PUT", RESOURCE, late)
            });
            wait_held(&proxy);
            revoke(&daemon, token);
            proxy.forward_held();
            writing.join().unwrap()
        })
    };
    let (status, body) = write_across_revocation(&deploy(&daemon, "guest", None));
    assert_eq!(status, 409, "{body}");
    assert_eq!(resource(&daemon), Value::Null);
    let (status, body) = leased(&daemon, &taker.value, &lease, "PUT", LEASE_PATH, None);
    assert_eq!(status, 200, "the taker's lease lives on: {body}");

    let (status, body) = write_across_revocation(&taker);
    assert_eq!(status, 409, "{body}");
    assert_eq!(resource(&daemon), Value::Null);
}

#[test]
fn a_request_body_that_stops_arriving_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config(None));
    let late = json!({ "name": "late", "role": "admin" });
    let held = daemon.hold_remote_request("POST", "/api-tokens", ADMIN, &[], late);
    let started = Instant::now();
    let (status, body) = held.answer();
    assert_eq!(status, 408, "{body}");
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(25)..Duration::from_secs(45)).contains(&waited),
        "answered after {waited:?}"
    );
    assert!(token_names(&daemon).is_empty());
}

#[test]
fn a_mint_whose_client_disconnects_leaves_its_token_revocable() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let laptop = admin(&daemon, "laptop");

    let late = json!({ "name": "late", "role": "admin" });
    let document = format!("{}/_organism/api-tokens.json", bucket.name);
    let mint = ("POST", "/api-tokens");
    abandon(&daemon, &proxy, &document, mint, &laptop.value, &[], late);
    revoke(&daemon, &laptop);
    let (status, body) = daemon.remote_request("GET", "/status", Some(&laptop.value), None);
    assert_eq!(status, 401, "{body}");
    // What it minted is there to see, and to revoke.
    assert_eq!(token_names(&daemon), ["late"]);
}

#[test]
fn a_mint_whose_write_lost_its_answer_is_settled() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let laptop = admin(&daemon, "laptop");
    let object = format!("{}/_organism/api-tokens.json", bucket.name);
    let mint_unanswered = |name: &str| {
        proxy.hold_first_response_matching(&format!("PUT /{object}"));
        thread::scope(|scope| {
            let minting = scope.spawn(|| {
                let body = Some(json!({ "name": name, "role": "admin" }));
                daemon.remote_request("POST", "/api-tokens", Some(&laptop.value), body)
            });
            wait_response_held(&proxy);
            proxy.drop_held_response();
            minting.join().unwrap()
        })
    };

    let (status, body) = mint_unanswered("landed");
    assert_eq!(status, 201, "{body}");
    assert_eq!(token_names(&daemon), ["landed", "laptop"]);

    // While the document can't be read again, nobody knows it landed.
    proxy.refuse_matching(Some(&format!("GET /{object}")));
    let (status, body) = mint_unanswered("unknown");
    assert_eq!(status, 500, "{body}");
    proxy.refuse_matching(None);
    revoke(&daemon, &laptop);
    assert_eq!(token_names(&daemon), ["landed", "unknown"]);
}

#[test]
fn a_revocation_whose_client_disconnects_completes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    take(&daemon, &leaked.value);

    let document = format!("{}/_organism/api-tokens.json", bucket.name);
    let path = format!("/api-tokens/{}", leaked.id);
    let delete = ("DELETE", path.as_str());
    abandon(&daemon, &proxy, &document, delete, ADMIN, &[], json!({}));
    wait_until("the leaked token's lease to end", HOLD_TIMEOUT, || {
        (acquire(&daemon, &next.value).0 == 201).then_some(())
    });
    assert_eq!(token_names(&daemon), ["next"]);
}

#[test]
fn a_lease_whose_taker_disconnects_ends_with_its_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);

    let record = format!("{}/{LEASE_RECORD}", bucket.name);
    let body = json!({ "holder": "a test deploy", "ttlSeconds": 3600 });
    let taking = ("POST", LEASE_PATH);
    abandon(&daemon, &proxy, &record, taking, &leaked.value, &[], body);
    revoke(&daemon, &leaked);
    take(&daemon, &next.value);
}

#[test]
fn a_lease_whose_write_lost_its_answer_ends_with_its_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    let record = format!("{}/{LEASE_RECORD}", bucket.name);
    let take_unanswered = || {
        proxy.hold_first_response_matching(&format!("PUT /{record}"));
        thread::scope(|scope| {
            let taking = scope.spawn(|| acquire(&daemon, &leaked.value));
            wait_response_held(&proxy);
            proxy.drop_held_response();
            taking.join().unwrap()
        })
    };

    // Found landed, so its taker gets the lease.
    let (status, body) = take_unanswered();
    assert_eq!(status, 201, "{body}");
    let lease = body["token"].as_str().unwrap();
    let (status, body) = leased(&daemon, &leaked.value, lease, "DELETE", LEASE_PATH, None);
    assert_eq!(status, 204, "{body}");

    // While the record can't be read again, organismd doesn't know of it.
    proxy.refuse_matching(Some(&format!("GET /{record}")));
    let (status, body) = take_unanswered();
    assert_eq!(status, 409, "{body}");
    proxy.refuse_matching(None);
    revoke(&daemon, &leaked);
    take(&daemon, &next.value);
}

#[test]
fn a_renewal_whose_client_disconnects_still_records_its_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, config(None));
    let leaked = deploy(&daemon, "leaked", None);
    let next = deploy(&daemon, "next", None);
    let lease = take(&daemon, &leaked.value);
    daemon.stop();
    forget_api_token(&bucket);

    let proxy = harness.proxy();
    let daemon = proxied(&harness, &bucket, &proxy);
    let record = format!("{}/{LEASE_RECORD}", bucket.name);
    let (bearer, headers) = (&leaked.value, presenting(&lease));
    let renewal = ("PUT", LEASE_PATH);
    abandon(
        &daemon,
        &proxy,
        &record,
        renewal,
        bearer,
        &headers,
        json!({}),
    );
    revoke(&daemon, &leaked);
    take(&daemon, &next.value);
}
