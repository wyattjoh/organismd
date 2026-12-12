//! The TCP API's stored tokens (ADR 0016): an admin token reaches every
//! route, an observer reads, and a deploy token reaches only the Apps, State
//! and Stack leases of its Scope, one Alchemy stack's stages.

mod harness;

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, greeter, only_worker};
use serde_json::{Value, json};

#[test]
fn d1_operator_requires_capability_and_scope_and_refuses_during_roll() {
    use std::time::Duration;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            api_token: Some(String::new()),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    );
    let (_, shop) = mint(
        &daemon,
        deploy("shop", "Shop", &["prod"], &["create", "operator"]),
    );
    let (_, plain) = mint(&daemon, deploy("plain", "Shop", &["prod"], &[]));
    let (_, other) = mint(&daemon, deploy("other", "Other", &["prod"], &["operator"]));
    let (_, observer) = mint(&daemon, json!({ "name": "observer", "role": "observer" }));
    let lease = Lease::take(&daemon, &shop, "Shop", "prod");
    let (status, body) = lease.send(
        &daemon,
        &shop,
        "POST",
        "/apps",
        Some(json!({"name":"shop"})),
    );
    assert_eq!(status, 201, "{body}");
    let sql = json!({"sql": "SELECT ? AS answer", "params": [42]});
    let query = "/apps/shop/d1/main%2F%C3%BC/query";
    let list = "/apps/shop/d1/main%2F%C3%BC/migrations";
    let run = |token: &str, path: &str| {
        daemon.remote_request("POST", path, Some(token), Some(sql.clone()))
    };
    assert_eq!(run(&shop, query).0, 503);

    let stage = |greeting, migrations| {
        let mut artifact = greeter(greeting);
        artifact["d1Migrations"] = migrations;
        artifact["config"]["d1_databases"] = json!([{
            "binding": "DB", "database_name": "display", "database_id": "main/ü", "preview_database_id": "preview"
        }]);
        daemon.stage(artifact)
    };
    let commit = |artifact: &str| {
        lease.send(
            &daemon,
            &shop,
            "POST",
            "/apps/shop/commit",
            Some(only_worker("shop", artifact)),
        )
    };
    let (status, body) = commit(&stage("v1", json!([])));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());

    let (status, body) = run(&shop, query);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(body[0]["results"], json!([{"answer": 42}]));
    assert_eq!(
        daemon.remote_request("GET", list, Some(&shop), None),
        (200, json!([]))
    );
    for token in [&plain, &other, &observer] {
        assert_eq!(run(token, query).0, 403);
        assert_eq!(daemon.remote_request("GET", list, Some(token), None).0, 403);
    }
    for unbound in ["preview", "display", "constructor"] {
        assert_eq!(run(&shop, &format!("/apps/shop/d1/{unbound}/query")).0, 404);
    }
    let output = daemon.organismctl(&[
        "d1",
        "shop",
        "execute",
        "main/ü",
        "--command",
        "SELECT 7 AS answer",
        "--json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result[0]["results"], json!([{"answer": 7}]));
    let output = daemon.organismctl(&["d1", "shop", "migrations", "list", "main/ü", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!([])
    );

    let old_address = daemon.app_address("shop");
    let next = stage(
        "v2",
        json!([{
            "name": "migrations/1_items.sql",
            "content": "CREATE TABLE scoped_items (n); INSERT INTO scoped_items VALUES (8);",
        }]),
    );
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    std::thread::scope(|threads| {
        let rolling = threads.spawn(|| commit(&next));
        harness::wait_until(
            "candidate Registry publication",
            Duration::from_secs(10),
            || proxy.holding().then_some(()),
        );
        let query_status = run(&shop, query).0;
        let list_status = daemon.remote_request("GET", list, Some(&shop), None).0;
        let old_endpoint_closed = harness::try_http_get(
            &old_address,
            &old_address,
            "/",
            Some(Duration::from_secs(1)),
        )
        .is_err();
        proxy.forward_held();
        assert!(
            old_endpoint_closed,
            "old Instance still serving after the migration phase"
        );
        assert_eq!(query_status, 409);
        assert_eq!(list_status, 409);
        let (status, body) = rolling.join().unwrap();
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    });
    let (status, history) = daemon.remote_request("GET", list, Some(&shop), None);
    assert_eq!(status, 200, "{history}");
    assert_eq!(history[0]["name"], "1_items.sql");

    // Crash restore also owns the lifecycle lock, but is not a Roll.
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let pid = view["nodes"][0]["pid"].as_u64().unwrap() as u32;
    proxy.hold_first_matching(&format!(
        "GET /{}/_organism/artifacts/{next}.json",
        bucket.name
    ));
    harness::signal(pid, libc::SIGKILL);
    harness::wait_until(
        "crash restore reading the Artifact",
        Duration::from_secs(15),
        || proxy.holding().then_some(()),
    );
    let during_restore = (
        run(&shop, query).0,
        daemon.remote_request("GET", list, Some(&shop), None).0,
    );
    proxy.forward_held();
    assert_eq!(during_restore, (503, 503));
}

/// The break-glass admin token in organismd's environment.
const ADMIN: &str = "a-break-glass-admin-token-long-enough";

fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string()
}

/// A daemon serving the TCP API with `admin` as its environment's admin
/// token (empty for none).
fn daemon(harness: &Harness, bucket: &harness::TestBucket, admin: &str) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            api_token: Some(admin.to_string()),
            secrets_identity: Some(identity()),
            ..DaemonConfig::default()
        },
    )
}

/// Mints a token over the Unix socket and returns `(id, token)`.
fn mint(daemon: &Daemon, body: Value) -> (String, String) {
    let (status, minted) = daemon.request("POST", "/api-tokens", Some(body.clone()));
    assert_eq!(status, 201, "mint {body}: {minted}");
    (
        minted["id"].as_str().unwrap().to_string(),
        minted["token"].as_str().unwrap().to_string(),
    )
}

fn deploy(name: &str, stack: &str, stages: &[&str], allow: &[&str]) -> Value {
    json!({
        "name": name,
        "role": "deploy",
        "scope": { "stack": stack, "stages": stages, "allow": allow },
    })
}

/// A Stack lease a deploy token took over TCP.
struct Lease {
    stack: String,
    stage: String,
    token: String,
}

impl Lease {
    fn try_take(daemon: &Daemon, bearer: &str, stack: &str, stage: &str) -> (u16, Value) {
        daemon.remote_request(
            "POST",
            &format!("/state/stacks/{stack}/stages/{stage}/lease"),
            Some(bearer),
            Some(json!({ "holder": "a test deploy" })),
        )
    }

    fn take(daemon: &Daemon, bearer: &str, stack: &str, stage: &str) -> Self {
        let (status, body) = Self::try_take(daemon, bearer, stack, stage);
        assert_eq!(status, 201, "acquire {stack}/{stage}: {body}");
        Self {
            stack: stack.to_string(),
            stage: stage.to_string(),
            token: body["token"].as_str().unwrap().to_string(),
        }
    }

    /// Sends a request presenting this lease with `bearer`.
    fn send(
        &self,
        daemon: &Daemon,
        bearer: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        daemon.remote_request_with(
            method,
            path,
            Some(bearer),
            &[
                ("Organism-Stack-Lease", &self.token),
                ("Organism-Stack", &self.stack),
                ("Organism-Stage", &self.stage),
            ],
            body,
        )
    }
}

#[test]
fn api_tokens_authenticate_by_role_and_survive_a_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // No admin token in the environment: stored tokens alone authenticate.
    let mut daemon = daemon(&harness, &bucket, "");

    let created = daemon.organismctl(&["token", "create", "--name", "console", "--observer"]);
    assert!(created.status.success(), "{created:?}");
    let observer = String::from_utf8(created.stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(observer.starts_with("organism-api."), "{observer}");
    let (_, admin) = mint(&daemon, json!({ "name": "laptop", "role": "admin" }));
    let (_, shop) = mint(&daemon, deploy("shop-ci", "Shop", &["prod"], &[]));

    // Neither no token, an empty one, a near miss, nor an App token's shape
    // authenticates.
    assert_eq!(daemon.remote_request("GET", "/status", None, None).0, 401);
    assert_eq!(
        daemon.remote_request("GET", "/status", Some(""), None).0,
        401
    );
    let near = format!("{}x", &observer[..observer.len() - 1]);
    assert_eq!(
        daemon.remote_request("GET", "/status", Some(&near), None).0,
        401
    );
    let app_token_shape = observer.trim_start_matches("organism-api.");
    let (status, _) = daemon.remote_request("GET", "/status", Some(app_token_shape), None);
    assert_eq!(status, 401);

    // The observer reads, and changes nothing.
    let (status, body) = daemon.remote_request("GET", "/status", Some(&observer), None);
    assert_eq!(status, 200, "{body}");
    let app = json!({ "name": "shop" });
    let (status, body) = daemon.remote_request("POST", "/apps", Some(&observer), Some(app.clone()));
    assert_eq!(status, 403, "{body}");
    let (status, _) = daemon.remote_request("GET", "/api-tokens", Some(&observer), None);
    assert_eq!(status, 403);
    // A deploy token reaches neither the events nor the tokens.
    assert_eq!(
        daemon.remote_request("GET", "/events", Some(&shop), None).0,
        403
    );
    let minted = json!({ "name": "escalate", "role": "admin" });
    let (status, _) = daemon.remote_request("POST", "/api-tokens", Some(&shop), Some(minted));
    assert_eq!(status, 403);
    // A stored admin token reaches everything.
    let (status, body) = daemon.remote_request("POST", "/apps", Some(&admin), Some(app));
    assert_eq!(status, 201, "{body}");

    // The list never holds a token's value or hash.
    let listed = daemon.organismctl(&["token", "list", "--json"]);
    assert!(listed.status.success(), "{listed:?}");
    let listed = String::from_utf8(listed.stdout).unwrap();
    for name in ["console", "laptop", "shop-ci"] {
        assert!(listed.contains(name), "{listed}");
    }
    assert!(
        !listed.contains("sha256") && !listed.contains(&observer),
        "{listed}"
    );
    let table = daemon.organismctl(&["token", "list"]);
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains("deploy stack Shop stages prod"), "{table}");

    // A revoked token fails the very next request.
    let console: Vec<Value> = serde_json::from_str(&listed).unwrap();
    let id = console
        .iter()
        .find(|token| token["name"] == "console")
        .and_then(|token| token["id"].as_str())
        .unwrap()
        .to_string();
    let revoked = daemon.organismctl(&["token", "revoke", &id]);
    assert!(revoked.status.success(), "{revoked:?}");
    assert_eq!(
        daemon
            .remote_request("GET", "/status", Some(&observer), None)
            .0,
        401
    );
    assert_eq!(
        daemon
            .request("DELETE", &format!("/api-tokens/{id}"), None)
            .0,
        404
    );

    // Tokens live in the bucket, as hashes: a new lease holder keeps them.
    let stored = bucket.get("_organism/api-tokens.json").unwrap();
    assert!(
        !stored.contains(&admin) && !stored.contains(&shop),
        "{stored}"
    );
    daemon.stop();
    let restarted = self::daemon(&harness, &bucket, "");
    let (status, body) = restarted.remote_request("GET", "/apps/shop", Some(&admin), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        restarted
            .remote_request("GET", "/version", Some(&shop), None)
            .0,
        200
    );
    assert_eq!(
        restarted
            .remote_request("GET", "/status", Some(&observer), None)
            .0,
        401
    );
}

#[test]
fn an_unreadable_token_document_refuses_the_start() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    bucket.put("_organism/api-tokens.json", "not json");

    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            api_token: Some(ADMIN.to_string()),
            ..DaemonConfig::default()
        },
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("_organism/api-tokens.json"), "{stderr}");
}

#[test]
fn a_deploy_token_reaches_only_its_scopes_apps() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, ADMIN);
    let (_, shop) = mint(
        &daemon,
        deploy("shop-ci", "Shop", &["prod", "pr-*"], &["create", "delete"]),
    );
    let (_, blog) = mint(
        &daemon,
        deploy("blog-ci", "Blog", &["prod"], &["create", "delete"]),
    );
    let (_, observer) = mint(&daemon, json!({ "name": "console", "role": "observer" }));

    // A deploy token takes only its own stages' leases.
    let shop_lease = Lease::take(&daemon, &shop, "Shop", "prod");
    let blog_lease = Lease::take(&daemon, &blog, "Blog", "prod");
    assert_eq!(Lease::try_take(&daemon, &blog, "Shop", "dev").0, 403);
    assert_eq!(Lease::try_take(&daemon, &shop, "Shop", "dev").0, 403);

    // Creates need the lease and record its stack and stage.
    let (status, body) = daemon.remote_request(
        "POST",
        "/apps",
        Some(&shop),
        Some(json!({ "name": "shop" })),
    );
    assert_eq!(status, 403, "an unleased create: {body}");
    let (status, body) = shop_lease.send(
        &daemon,
        &shop,
        "POST",
        "/apps",
        Some(json!({ "name": "shop", "owner": "shop" })),
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        body["managedBy"],
        json!({ "stack": "Shop", "stage": "prod" })
    );
    let (status, body) = blog_lease.send(
        &daemon,
        &blog,
        "POST",
        "/apps",
        Some(json!({ "name": "blog" })),
    );
    assert_eq!(status, 201, "{body}");
    // Presenting another stack's lease is refused before anything is read.
    let (status, _) = shop_lease.send(
        &daemon,
        &blog,
        "POST",
        "/apps",
        Some(json!({ "name": "squat" })),
    );
    assert_eq!(status, 403);

    // The shop deploys its own App.
    let (status, body) =
        shop_lease.send(&daemon, &shop, "POST", "/artifacts", Some(greeter("hello")));
    assert_eq!(status, 201, "{body}");
    let artifact = body["id"].as_str().unwrap().to_string();
    let (status, body) = shop_lease.send(
        &daemon,
        &shop,
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &artifact)),
    );
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let version = body["version"].clone();
    for path in ["/apps/shop", "/apps/shop/config", "/apps/shop/workers"] {
        let (status, body) = daemon.remote_request("GET", path, Some(&shop), None);
        assert_eq!(status, 200, "{path}: {body}");
    }
    // The blog's token reaches nothing of the shop's, leased or not.
    let refused: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", "/apps/shop".into(), None),
        ("GET", "/apps/shop/config".into(), None),
        ("GET", "/apps/shop/workers".into(), None),
        (
            "POST",
            "/apps/shop/celld".into(),
            Some(json!({ "args": ["kv", "list", "values"] })),
        ),
        ("POST", "/apps/shop/storage-credentials/rotate".into(), None),
    ];
    for (method, path, body) in &refused {
        let (status, answer) = daemon.remote_request(method, path, Some(&blog), body.clone());
        assert_eq!(status, 403, "{method} {path}: {answer}");
    }
    let leased: Vec<(&str, &str, Option<Value>)> = vec![
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "env": { "STOLEN": "1" } })),
        ),
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "owner": "blog", "adopt": true })),
        ),
        (
            "POST",
            "/apps/shop/commit",
            Some(only_worker("shop", &artifact)),
        ),
        ("DELETE", "/apps/shop", None),
    ];
    for (method, path, body) in &leased {
        let (status, answer) = blog_lease.send(&daemon, &blog, method, path, body.clone());
        assert_eq!(
            status, 403,
            "{method} {path} under the blog's lease: {answer}"
        );
        // Without a lease a deploy token changes nothing either.
        let (status, answer) = daemon.remote_request(method, path, Some(&shop), body.clone());
        assert_eq!(status, 403, "{method} {path} unleased: {answer}");
    }
    // Nothing changed: owner, managers, Version and env.
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(view["owner"], "shop");
    assert_eq!(
        view["managedBy"],
        json!({ "stack": "Shop", "stage": "prod" })
    );
    assert_eq!(view["version"], version);
    assert_eq!(view["env"], json!({}));

    // Status shows a deploy token its own Apps and the Organism-wide facts
    // a deploy needs, nothing more; an observer sees everything.
    let (status, scoped) = daemon.remote_request("GET", "/status", Some(&blog), None);
    assert_eq!(status, 200, "{scoped}");
    let names = |status: &Value| -> Vec<String> {
        (status["apps"].as_array().unwrap().iter())
            .map(|app| app["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&scoped), ["blog"]);
    assert_eq!(
        scoped["tailscale"],
        json!({ "enabled": false, "magicDnsSuffix": null })
    );
    assert!(
        scoped["public"]["enabled"].is_boolean() && scoped["id"].is_string(),
        "{scoped}"
    );
    let (_, full) = daemon.remote_request("GET", "/status", Some(&observer), None);
    assert_eq!(names(&full), ["blog", "shop"]);
    for path in ["/apps/shop", "/apps/shop/workers"] {
        assert_eq!(
            daemon.remote_request("GET", path, Some(&observer), None).0,
            200
        );
    }
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shop/config", Some(&observer), None)
            .0,
        403
    );

    // An App no stack manages is an admin's alone.
    daemon.create_app("legacy");
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/legacy", Some(&shop), None)
            .0,
        403
    );
    let (status, _) = shop_lease.send(
        &daemon,
        &shop,
        "PATCH",
        "/apps/legacy",
        Some(json!({ "owner": "shop", "adopt": true })),
    );
    assert_eq!(status, 403);
    let (status, body) = daemon.remote_request("GET", "/apps/legacy", Some(ADMIN), None);
    assert_eq!(status, 200, "the environment's token stays admin: {body}");

    // A takeover moves an App between the Scope's own stages.
    let preview = Lease::take(&daemon, &shop, "Shop", "pr-7");
    let (status, body) = preview.send(
        &daemon,
        &shop,
        "POST",
        "/apps",
        Some(json!({ "name": "shop-pr-7", "owner": "pr" })),
    );
    assert_eq!(status, 201, "{body}");
    let (status, body) = shop_lease.send(
        &daemon,
        &shop,
        "PATCH",
        "/apps/shop-pr-7",
        Some(json!({ "owner": "prod", "adopt": true })),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["managedBy"],
        json!({ "stack": "Shop", "stage": "prod" })
    );

    // A name the blog reached, deleted and created again by the shop, is
    // the blog's no longer.
    let (status, body) = blog_lease.send(
        &daemon,
        &blog,
        "POST",
        "/apps",
        Some(json!({ "name": "shared" })),
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shared", Some(&blog), None)
            .0,
        200
    );
    let (status, body) = blog_lease.send(&daemon, &blog, "DELETE", "/apps/shared", None);
    assert_eq!(status, 204, "{body}");
    let (status, body) = shop_lease.send(
        &daemon,
        &shop,
        "POST",
        "/apps",
        Some(json!({ "name": "shared" })),
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shared", Some(&blog), None)
            .0,
        403
    );
    let mut commit = only_worker("shared", &artifact);
    commit["secrets"] = json!({"shared": {"TOKEN": {"type": "secret_text", "text": "synthetic"}}});
    let (status, _) = blog_lease.send(&daemon, &blog, "POST", "/apps/shared/commit", Some(commit));
    assert_eq!(status, 403);
}

#[test]
fn capabilities_and_app_names_bound_a_deploy_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, ADMIN);
    let (_, plain) = mint(&daemon, deploy("plain", "Shop", &["prod"], &[]));
    let named = json!({
        "name": "named",
        "role": "deploy",
        "scope": { "stack": "Shop", "stages": ["prod"], "apps": ["shop-*"], "allow": ["create"] },
    });
    let (_, named) = mint(&daemon, named);
    let lease = Lease::take(&daemon, &plain, "Shop", "prod");

    // Without `create` and `delete`, neither happens.
    let (status, body) = lease.send(
        &daemon,
        &plain,
        "POST",
        "/apps",
        Some(json!({ "name": "shop-a" })),
    );
    assert_eq!(status, 403, "{body}");
    assert!(body["error"].as_str().unwrap().contains("create"), "{body}");
    let (status, body) = lease.send(
        &daemon,
        &named,
        "POST",
        "/apps",
        Some(json!({ "name": "other" })),
    );
    assert_eq!(status, 403, "a name outside `apps`: {body}");
    let (status, body) = lease.send(
        &daemon,
        &named,
        "POST",
        "/apps",
        Some(json!({ "name": "shop-a" })),
    );
    assert_eq!(status, 201, "{body}");
    let (status, _) = lease.send(&daemon, &plain, "DELETE", "/apps/shop-a", None);
    assert_eq!(status, 403);
    let (status, _) = daemon.remote_request(
        "POST",
        "/apps/shop-a/celld",
        Some(&plain),
        Some(json!({ "args": ["kv", "list", "values"] })),
    );
    assert_eq!(status, 403, "operator commands need `operator`");
    let (status, _) = lease.send(
        &daemon,
        &plain,
        "PATCH",
        "/apps/shop-a",
        Some(json!({ "env": { "A": "1" } })),
    );
    assert_eq!(status, 200, "deploying needs no capability");

    // A malformed Scope is refused when minted.
    for scope in [
        json!({ "stack": "Shop", "stages": [] }),
        json!({ "stack": "Shop", "stages": ["p*d"] }),
        json!({ "stack": "Shop", "stages": ["prod"], "hostnames": ["a.example.com"] }),
    ] {
        let body = json!({ "name": "bad", "role": "deploy", "scope": scope });
        let (status, answer) = daemon.request("POST", "/api-tokens", Some(body));
        assert_eq!(status, 400, "{scope}: {answer}");
    }
    let body = json!({ "name": "bad", "role": "deploy" });
    assert_eq!(daemon.request("POST", "/api-tokens", Some(body)).0, 400);
}

#[test]
fn a_deploy_token_reaches_only_its_scopes_state() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, ADMIN);
    let (_, shop) = mint(&daemon, deploy("shop-ci", "Shop", &["prod", "pr-*"], &[]));
    let (_, blog) = mint(&daemon, deploy("blog-ci", "Blog", &["prod"], &["delete"]));

    // The blog's State, written with its own lease.
    let blog_lease = Lease::take(&daemon, &blog, "Blog", "prod");
    let resource = "/state/stacks/Blog/stages/prod/resources/db";
    let (status, body) = blog_lease.send(
        &daemon,
        &blog,
        "PUT",
        resource,
        Some(json!({ "password": "blog's" })),
    );
    assert_eq!(status, 200, "{body}");
    let shop_lease = Lease::take(&daemon, &shop, "Shop", "prod");
    let (status, body) = shop_lease.send(
        &daemon,
        &shop,
        "PUT",
        "/state/stacks/Shop/stages/prod/output",
        Some(json!({ "ok": true })),
    );
    assert_eq!(status, 200, "{body}");
    // A preview stage matches the Scope's prefix.
    Lease::take(&daemon, &shop, "Shop", "pr-12");

    // The shop reads, writes and leases none of the blog's.
    for (method, path) in [
        ("GET", resource),
        ("GET", "/state/stacks/Blog/stages/prod/resources"),
        ("GET", "/state/stacks/Blog/stages/prod/output"),
        ("GET", "/state/stacks/Blog/stages/prod/replaced-resources"),
        ("GET", "/state/stacks/Blog/stages"),
        ("DELETE", "/state/stacks/Blog?stage=prod"),
    ] {
        let (status, body) = daemon.remote_request(method, path, Some(&shop), None);
        assert_eq!(status, 403, "{method} {path}: {body}");
    }
    let (status, _) = blog_lease.send(
        &daemon,
        &shop,
        "PUT",
        resource,
        Some(json!({ "password": "shop's" })),
    );
    assert_eq!(status, 403);
    for method in ["PUT", "DELETE"] {
        let path = "/state/stacks/Blog/stages/prod/lease";
        let (status, _) = blog_lease.send(&daemon, &shop, method, path, None);
        assert_eq!(status, 403, "{method} the blog's lease");
    }
    let (status, body) = daemon.remote_request("GET", resource, Some(&blog), None);
    assert_eq!((status, body), (200, json!({ "password": "blog's" })));

    // Listings name only the Scope's stack and stages.
    let (status, body) = daemon.remote_request("GET", "/state/stacks", Some(&shop), None);
    assert_eq!((status, body), (200, json!(["Shop"])));
    let (_, everything) = daemon.remote_request("GET", "/state/stacks", Some(ADMIN), None);
    assert_eq!(everything, json!(["Blog", "Shop"]));
    let (status, body) =
        daemon.remote_request("GET", "/state/stacks/Shop/stages", Some(&shop), None);
    assert_eq!((status, body), (200, json!(["prod"])));

    // A whole stack goes only with every stage in the Scope and `delete`.
    let (status, body) = blog_lease.send(&daemon, &blog, "DELETE", "/state/stacks/Blog", None);
    assert_eq!(status, 403, "{body}");
    let (status, body) = blog_lease.send(
        &daemon,
        &blog,
        "DELETE",
        "/state/stacks/Blog?stage=prod",
        None,
    );
    assert_eq!(status, 204, "{body}");
}

/// The digest key a deploy keys its secrets digests with (ADR 0017): an
/// admin and a deploy token holding a live lease of its Scope read it, for
/// that stack and stage only; another Scope's deploy token and an observer
/// are refused.
#[test]
fn a_deploy_token_reads_only_its_scopes_digest_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, ADMIN);
    let (_, shop) = mint(&daemon, deploy("shop-ci", "Shop", &["dev", "pr-*"], &[]));
    let (_, blog) = mint(&daemon, deploy("blog-ci", "Blog", &["*"], &[]));
    let (_, observer) = mint(&daemon, json!({ "name": "console", "role": "observer" }));
    let key_path =
        |stack: &str, stage: &str| format!("/state/stacks/{stack}/stages/{stage}/digest-key");

    // In its Scope, with the stage's lease, a deploy token reads the key.
    let dev = Lease::take(&daemon, &shop, "Shop", "dev");
    let (status, body) = dev.send(&daemon, &shop, "GET", &key_path("Shop", "dev"), None);
    assert_eq!(status, 200, "{body}");
    let key = body["key"].as_str().unwrap().to_string();
    assert_eq!(key.len(), 64);
    let preview = Lease::take(&daemon, &shop, "Shop", "pr-7");
    let (status, body) = preview.send(&daemon, &shop, "GET", &key_path("Shop", "pr-7"), None);
    assert_eq!(status, 200, "{body}");
    assert_ne!(body["key"], key);

    // An admin reads it too, with the lease.
    let (status, body) = dev.send(&daemon, ADMIN, "GET", &key_path("Shop", "dev"), None);
    assert_eq!((status, body["key"].as_str()), (200, Some(key.as_str())));

    // Another stack's or stage's key is refused before any lease check,
    // whatever lease the token presents.
    for (stack, stage) in [("Shop", "prod"), ("Blog", "dev")] {
        let (status, body) = dev.send(&daemon, &shop, "GET", &key_path(stack, stage), None);
        assert_eq!(status, 403, "{stack}/{stage}: {body}");
    }
    let blog_dev = Lease::take(&daemon, &blog, "Blog", "dev");
    let (status, body) = blog_dev.send(&daemon, &blog, "GET", &key_path("Shop", "dev"), None);
    assert_eq!(status, 403, "{body}");
    // In its Scope but without the stage's lease, it is refused too.
    let (status, body) = blog_dev.send(&daemon, &shop, "GET", &key_path("Shop", "dev"), None);
    assert_eq!(status, 409, "{body}");

    // An observer is refused, even with a live lease.
    let (status, body) = dev.send(&daemon, &observer, "GET", &key_path("Shop", "dev"), None);
    assert_eq!(status, 403, "{body}");
    assert!(body.get("key").is_none());
}
