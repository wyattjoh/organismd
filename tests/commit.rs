//! Staging an Artifact, Committing it to an App, and reaching the App's
//! Worker on its Node's reported port.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, TestBucket, counter, greeter, http_get, only_worker, signal,
    try_http_get, wait_until,
};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(30);

/// Commits `artifact` to `app`, checks that the answer names both, and
/// returns the Version it deployed.
fn commit(daemon: &Daemon, app: &str, artifact: &str) -> String {
    let body = daemon.commit(app, artifact);
    assert_eq!(body["app"], app);
    assert_eq!(body["artifact"], artifact);
    body["version"]
        .as_str()
        .expect("the version is a string")
        .to_string()
}

#[test]
fn a_committed_artifact_serves_on_its_node_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let first = daemon.stage(greeter("hello v1"));
    assert_eq!(first.len(), 64, "{first}");
    assert_eq!(
        bucket.keys("_organism/artifacts"),
        [format!("_organism/artifacts/{first}.json")]
    );
    let version = commit(&daemon, "shop", &first);

    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version.as_str());
    assert_eq!(app["nodes"][0]["healthy"], true, "{app}");
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello v1".to_string()));

    let second = daemon.stage(greeter("hello v2"));
    assert_ne!(second, first);
    let next = commit(&daemon, "shop", &second);
    assert_ne!(next, version);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello v2".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], next.as_str());
}

/// A member answering fetches with its `GREETING` var, with a named
/// entrypoint for RPC, and a `CALLER` binding back to the anchor's script
/// name `api`.
fn member_greeter(greeting: &str) -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
import { WorkerEntrypoint } from "cloudflare:workers";
export class Named extends WorkerEntrypoint {
  hello(name) { return `${this.env.GREETING}, ${name}`; }
}
export default {
  fetch(request, env) {
    if (new URL(request.url).pathname === "/back") {
      return env.CALLER.fetch("http://api/leaf");
    }
    return new Response(env.GREETING);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "GREETING": greeting },
            "services": [{ "binding": "CALLER", "service": "api" }],
        },
    })
}

/// An anchor reaching the member `greeter` by fetch, by RPC on its
/// `Named` entrypoint, and back to itself through it.
fn caller() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    switch (new URL(request.url).pathname) {
      case "/fetch": return env.GREETER.fetch("http://greeter/");
      case "/rpc": return new Response(await env.NAMED.hello("api"));
      case "/back": return env.GREETER.fetch("http://greeter/back");
      default: return new Response("leaf");
    }
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [
                { "binding": "GREETER", "service": "greeter" },
                { "binding": "NAMED", "service": "greeter", "entrypoint": "Named" },
            ],
        },
    })
}

#[test]
fn an_anchor_reaches_its_member() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let api = daemon.stage(caller());
    let commit_with = |greeting: &str| {
        let greeter = daemon.stage(member_greeter(greeting));
        let artifacts = json!([
            { "artifact": greeter, "script": "greeter" },
            { "artifact": api, "script": "api" },
        ]);
        let (status, body) = daemon.request(
            "POST",
            "/apps/shop/commit",
            Some(json!({ "workers": artifacts, "defaultScript": "api" })),
        );
        assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
        assert_eq!(body["artifact"], api.as_str());
    };
    commit_with("hello");
    assert_eq!(daemon.app_get("shop", "/"), (200, "leaf".to_string()));
    assert_eq!(daemon.app_get("shop", "/fetch"), (200, "hello".to_string()));
    assert_eq!(
        daemon.app_get("shop", "/rpc"),
        (200, "hello, api".to_string())
    );
    assert_eq!(daemon.app_get("shop", "/back"), (200, "leaf".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], api.as_str());

    // Only the member `greeter` changes; the forced reload picks it up.
    commit_with("howdy");
    assert_eq!(daemon.app_get("shop", "/fetch"), (200, "howdy".to_string()));
    assert_eq!(
        daemon.app_get("shop", "/rpc"),
        (200, "howdy, api".to_string())
    );
}

/// A router sending a request whose Host starts with `greeter.` to the
/// Worker `greeter`, and every other request to `api`, the anchor.
fn router() -> Value {
    json!({
        "module": {
            "name": "router.js",
            "content": r#"
export default {
  fetch(request, env) {
    const label = (request.headers.get("Host") ?? "").split(".")[0];
    return (label === "greeter" ? env.GREETER : env.API).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [
                { "binding": "GREETER", "service": "greeter" },
                { "binding": "API", "service": "api" },
            ],
        },
    })
}

#[test]
fn a_router_serves_the_app_and_its_anchor_keeps_its_durable_objects() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let commit = |artifacts: Value| {
        let request = json!({ "workers": artifacts, "defaultScript": "api" });
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
        body
    };
    let count = || daemon.app_get("shop", "/?name=kept");

    let api = daemon.stage(counter());
    commit(json!([{ "artifact": api, "script": "api" }]));
    assert_eq!(count(), (200, "1".to_string()));

    // The router deploys last, so it serves the App, while the anchor
    // stays under its own script and keeps its Durable Objects.
    let greeter = daemon.stage(greeter("hello"));
    let router = daemon.stage(router());
    let body = commit(json!([
        { "artifact": greeter, "script": "greeter" },
        { "artifact": api, "script": "api" },
        { "artifact": router, "router": true },
    ]));
    assert_eq!(body["artifact"], router.as_str());
    assert_eq!(count(), (200, "2".to_string()));
    let address = daemon.app_address("shop");
    let response = try_http_get(&address, "greeter.example.test", "/", Some(NODE_TIMEOUT)).unwrap();
    assert_eq!((response.status, response.body.as_str()), (200, "hello"));

    // Without the router, the anchor serves the App again.
    commit(json!([{ "artifact": api, "script": "api" }]));
    let response = try_http_get(
        &address,
        "greeter.example.test",
        "/?name=kept",
        Some(NODE_TIMEOUT),
    )
    .unwrap();
    assert_eq!((response.status, response.body.as_str()), (200, "3"));

    let named = |script: &str| json!({ "artifact": greeter, "script": script });
    let routed = json!({ "artifact": router, "router": true });
    for (artifacts, error) in [
        (json!([routed]), "besides a router"),
        (
            json!([routed, named("api")]),
            "workers[0]: only the last Worker of a Commit can be the App's router",
        ),
        (
            json!([named("organism-router"), named("api"), routed]),
            "organism-router is reserved for the App's router",
        ),
    ] {
        let request = json!({ "workers": artifacts, "defaultScript": "api" });
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 400, "{artifacts} -> {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(error), "{body}");
    }
    daemon.create_app("organism-router");
    let request = json!({ "workers": [named("api"), routed], "defaultScript": "api" });
    let (status, body) = daemon.request("POST", "/apps/organism-router/commit", Some(request));
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("named like the script its router deploys under"),
        "{body}"
    );
}

/// One Worker of a Commit in the per-Worker shape, exposed nowhere.
fn member(artifact: &str, script: &str) -> Value {
    json!({ "artifact": artifact, "script": script, "service": null, "public": null })
}

#[test]
fn each_worker_deploys_under_its_own_script_and_unnamed_hosts_reach_the_default_script() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let commit = |request: Value| {
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
        body
    };
    let count = |host: &str| {
        let address = daemon.app_address("shop");
        let response = try_http_get(&address, host, "/?name=kept", Some(NODE_TIMEOUT)).unwrap();
        (response.status, response.body)
    };

    // The router's `API` binding reaches the Worker `api` by its own
    // script, which also serves every Host naming no Worker.
    let api = daemon.stage(counter());
    let greeter = daemon.stage(greeter("hello"));
    let router = daemon.stage(router());
    let body = commit(json!({
        "workers": [
            member(&greeter, "greeter"),
            member(&api, "api"),
            { "artifact": router, "router": true },
        ],
        "defaultScript": "api",
    }));
    assert_eq!(body["artifact"], router.as_str());
    assert_eq!(count("greeter.example.test"), (200, "hello".to_string()));
    assert_eq!(count("other.example.test"), (200, "1".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["defaultScript"], "api", "{app}");
    let scripts: Vec<&str> = (app["workers"].as_array().unwrap().iter())
        .map(|worker| worker["script"].as_str().unwrap())
        .collect();
    assert_eq!(scripts, ["greeter", "api", "organism-router"], "{app}");

    // Without a router the default script serves every Host, and its
    // Durable Objects stay keyed by its own script.
    commit(json!({ "workers": [member(&api, "api")], "defaultScript": "api" }));
    assert_eq!(count("greeter.example.test"), (200, "2".to_string()));

    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["workers"][0]["script"], "api", "{app}");

    let routed = json!({ "artifact": router, "router": true });
    for (request, error) in [
        (
            json!({ "workers": [member(&api, "api")], "defaultScript": "web" }),
            "defaultScript: web names no Worker of this Commit",
        ),
        (
            json!({
                "workers": [member(&api, "api"), member(&greeter, "greeter")],
                "defaultScript": "api",
            }),
            "defaultScript: api must be the last Worker of a Commit without a router",
        ),
        (
            json!({
                "workers": [member(&api, "api"), member(&greeter, "api"), routed],
                "defaultScript": "api",
            }),
            "workers[1].script: api names two Workers",
        ),
        (
            json!({ "workers": [{ "artifact": api }], "defaultScript": "api" }),
            "workers[0]",
        ),
        (
            json!({ "workers": [member(&api, "api")] }),
            "defaultScript: a Commit names",
        ),
        // The shape from before per-Worker exposure, whose last Worker
        // deployed under the App's name, is gone.
        (
            json!({ "workers": [member(&api, "api")], "artifacts": [api], "defaultScript": "api" }),
            "artifacts: ",
        ),
        (json!({ "artifacts": [api] }), "artifacts: "),
        (
            json!({ "artifacts": [{ "artifact": api, "script": "api" }] }),
            "artifacts: ",
        ),
    ] {
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request.clone()));
        assert_eq!(status, 400, "{request} -> {body}");
        let message = body["error"].as_str().unwrap_or_default();
        assert!(message.contains(error), "{request} -> {body}");
    }
}

#[test]
fn a_restored_app_serves_on_the_same_port() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("shop");
    let artifact = first.stage(greeter("restored"));
    let version = commit(&first, "shop", &artifact);
    let address = first.app_address("shop");
    assert_eq!(http_get(&address, "/"), (200, "restored".to_string()));
    first.stop();

    let second = harness.daemon(&bucket);
    let (_, app) = second.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version.as_str());
    assert_eq!(second.app_address("shop"), address);
    let served = wait_until("the restored App to serve", NODE_TIMEOUT, || {
        try_http_get(&address, &address, "/", Some(NODE_TIMEOUT))
            .ok()
            .filter(|response| response.status == 200)
            .map(|response| response.body)
    });
    assert_eq!(served, "restored");
}

const ACCESS_POLICY: &str =
    r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"#;

fn access_router(policy: Value) -> Value {
    json!({
        "module": { "name": "router.js", "content": "export default { fetch() { return new Response(null, {status: 403}) } };" },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [{ "binding": "__ORGANISM_WORKER_0", "service": "shop" }],
            "vars": {
                "__ORGANISM_ROUTES": json!({ "defaultScript": "__ORGANISM_WORKER_0", "services": {} }).to_string(),
                "__ORGANISM_ACCESS": json!({ "version": 1, "app": "shop", "bindings": {
                    "__ORGANISM_WORKER_0": { "script": "shop", "policy": policy }
                }}).to_string(),
            }
        }
    })
}

fn access_request(member: &str, router: &str) -> Value {
    json!({
        "defaultScript": "shop",
        "workers": [{
            "artifact": member, "script": "shop",
            "access": { "version": 1, "policyCount": 1, "requiresCaps": true,
                "digest": "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e" }
        }, { "artifact": router, "router": true }]
    })
}

#[test]
fn worker_access_requires_matching_artifact_and_survives_only_confined_restore() {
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
    let with_sandbox = |mode: &str| {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                sandbox: Some(mode.to_string()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut first = with_sandbox("landlock");
    first.create_app("shop");
    let (_, status) = first.request("GET", "/status", None);
    assert_eq!(status["workerAccessVersion"], 1);
    let member = first.stage(greeter("must not be served"));
    let router = first.stage(access_router(json!(ACCESS_POLICY)));
    let request = access_request(&member, &router);
    for (bad, why) in [
        (
            first.stage(access_router(Value::Null)),
            "missing marked router policy",
        ),
        (
            first.stage(access_router(json!("not JSON"))),
            "malformed policy IR",
        ),
        (first.stage(greeter("missing table")), "missing router"),
    ] {
        let (code, body) = first.request(
            "POST",
            "/apps/shop/commit",
            Some(access_request(&member, &bad)),
        );
        assert_eq!(code, 400, "{body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
    }
    let mut mismatched = request.clone();
    mismatched["workers"][0]["access"]["requiresCaps"] = json!(false);
    let (code, body) = first.request("POST", "/apps/shop/commit", Some(mismatched));
    assert_eq!(code, 400, "{body}");
    let (_, app) = first.request("GET", "/apps/shop", None);
    assert!(
        app["version"].is_null(),
        "an invalid Commit was activated: {app}"
    );

    let (code, body) = first.request("POST", "/apps/shop/commit", Some(request.clone()));
    assert_eq!(code, 200, "{body}");
    let version = body["version"].clone();
    assert_eq!(first.app_get("shop", "/").0, 403);
    first.stop();

    let mut restored = with_sandbox("landlock");
    let (_, app) = restored.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version);
    wait_until("the restored router to refuse HTTP", NODE_TIMEOUT, || {
        try_http_get(
            &restored.app_address("shop"),
            "shop.test",
            "/",
            Some(Duration::from_secs(1)),
        )
        .ok()
        .filter(|response| response.status == 403)
    });
    restored.stop();

    let unconfined = with_sandbox("none");
    let (_, app) = unconfined.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version);
    assert_eq!(app["nodes"], json!([]), "{app}");
    let (code, body) = unconfined.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(code, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("Landlock"),
        "{body}"
    );
}

#[test]
fn an_apps_config_is_its_committed_artifacts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("shop");

    let (status, body) = first.request("GET", "/apps/missing/config", None);
    assert_eq!(status, 404, "{body}");
    let (status, body) = first.request("GET", "/apps/shop/config", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({ "app": "shop", "version": null, "artifact": null, "config": null })
    );
    let (_, app) = first.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], Value::Null, "{app}");

    let old = first.stage(greeter("hello v1"));
    commit(&first, "shop", &old);
    // The vars a Commit adds are its Deployment's, never the Artifact's.
    let new = first.stage(greeter("hello v2"));
    let (status, body) = first.request(
        "POST",
        "/apps/shop/commit",
        Some({
            let mut request = only_worker("shop", &new);
            request["vars"] = json!({ "ADDED": "by the Commit" });
            request
        }),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", first.logs());
    let version = body["version"].as_str().expect("the version is a string");

    let (status, body) = first.request("GET", "/apps/shop/config", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["app"], "shop");
    assert_eq!(body["version"], version);
    assert_eq!(body["artifact"], new.as_str());
    assert_eq!(
        body["config"],
        json!({ "compatibility_date": "2026-09-01", "vars": { "GREETING": "hello v2" } })
    );
    let (_, app) = first.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], new.as_str(), "{app}");
    first.stop();

    // The Registry record keeps it.
    let second = harness.daemon(&bucket);
    let (_, body) = second.request("GET", "/apps/shop/config", None);
    assert_eq!(body["version"], version, "{body}");
    assert_eq!(body["artifact"], new.as_str(), "{body}");
    assert_eq!(body["config"]["vars"]["GREETING"], "hello v2");
}

/// A daemon with a secrets broker, so a Commit can issue its Deployment an
/// App token.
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

/// An Artifact's config as it was staged.
fn staged_config(artifact: &Value) -> Value {
    artifact["config"].clone()
}

#[test]
fn a_routed_apps_workers_are_its_committed_artifacts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = brokered(&harness, &bucket);
    daemon.create_app("shop");

    let greeter_artifact = member_greeter("hello");
    let api_artifact = caller();
    let router_artifact = router();
    let greeter = daemon.stage(greeter_artifact.clone());
    let api = daemon.stage(api_artifact.clone());
    let router = daemon.stage(router_artifact.clone());
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "workers": [
                { "artifact": greeter, "script": "greeter" },
                { "artifact": api, "script": "api" },
                { "artifact": router, "router": true },
            ],
            "defaultScript": "api",
            "vars": { "ADDED": "by the Commit" },
            "secrets": { "urlVar": "SECRETS_URL", "tokenVar": "SECRETS_TOKEN" },
        })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    let version = body["version"].as_str().expect("the version is a string");

    // Every Worker, in deploy order, with its config exactly as staged: no
    // vars the Commit added and no App token.
    let (status, body) = daemon.request("GET", "/apps/shop/workers", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "app": "shop",
            "version": version,
            "workers": [
                {
                    "role": "member",
                    "script": "greeter",
                    "artifact": greeter,
                    "config": staged_config(&greeter_artifact),
                },
                {
                    "role": "anchor",
                    "script": "api",
                    "artifact": api,
                    "config": staged_config(&api_artifact),
                },
                {
                    "role": "router",
                    "script": "organism-router",
                    "artifact": router,
                    "config": staged_config(&router_artifact),
                },
            ],
        })
    );

    // The App's view lists them, without configs.
    let listed = json!([
        { "role": "member", "script": "greeter", "artifact": greeter },
        { "role": "anchor", "script": "api", "artifact": api },
        { "role": "router", "script": "organism-router", "artifact": router },
    ]);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["workers"], listed, "{app}");
    let (_, status) = daemon.request("GET", "/status", None);
    let shop = (status["apps"].as_array().unwrap().iter())
        .find(|app| app["name"] == "shop")
        .expect("status lists the App");
    assert_eq!(shop["workers"], listed, "{status}");

    // The config endpoint still answers with the Artifact deployed last.
    let (status, body) = daemon.request("GET", "/apps/shop/config", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "app": "shop",
            "version": version,
            "artifact": router,
            "config": staged_config(&router_artifact),
        })
    );
}

#[test]
fn an_apps_workers_follow_its_last_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    first.create_app("shop");
    let workers = |daemon: &Daemon| {
        let (status, body) = daemon.request("GET", "/apps/shop/workers", None);
        assert_eq!(status, 200, "{body}");
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        (body, app["workers"].clone())
    };

    let (status, body) = first.request("GET", "/apps/missing/workers", None);
    assert_eq!(status, 404, "{body}");
    // Nothing is recorded before the first Commit.
    assert_eq!(
        workers(&first),
        (
            json!({ "app": "shop", "version": null, "workers": [] }),
            json!([])
        )
    );

    // Without a router, the anchor is last.
    let greeter_artifact = member_greeter("hello");
    let api_artifact = caller();
    let member = first.stage(greeter_artifact.clone());
    let api = first.stage(api_artifact.clone());
    let (status, body) = first.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "workers": [
                { "artifact": member, "script": "greeter" },
                { "artifact": api, "script": "api" },
            ],
            "defaultScript": "api",
        })),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", first.logs());
    let version = body["version"].as_str().unwrap().to_string();
    assert_eq!(
        workers(&first),
        (
            json!({
                "app": "shop",
                "version": version,
                "workers": [
                    {
                        "role": "member",
                        "script": "greeter",
                        "artifact": member,
                        "config": staged_config(&greeter_artifact),
                    },
                    {
                        "role": "anchor",
                        "script": "api",
                        "artifact": api,
                        "config": staged_config(&api_artifact),
                    },
                ],
            }),
            json!([
                { "role": "member", "script": "greeter", "artifact": member },
                { "role": "anchor", "script": "api", "artifact": api },
            ])
        )
    );

    // A single Worker is the anchor.
    let single_artifact = greeter("single");
    let single = first.stage(single_artifact.clone());
    let version = commit(&first, "shop", &single);
    assert_eq!(
        workers(&first),
        (
            json!({
                "app": "shop",
                "version": version,
                "workers": [{
                    "role": "anchor",
                    "script": "shop",
                    "artifact": single,
                    "config": staged_config(&single_artifact),
                }],
            }),
            json!([{ "role": "anchor", "script": "shop", "artifact": single }])
        )
    );
    first.stop();

    // A Version adopted from celld has no recorded Workers.
    harness.celld_deploy(&bucket, "shop", json!({}));
    let second = harness.daemon(&bucket);
    let (body, listed) = workers(&second);
    assert_ne!(body["version"], version.as_str(), "{body}");
    assert!(body["version"].is_string(), "{body}");
    assert_eq!(body["workers"], json!([]), "{body}");
    assert_eq!(listed, json!([]));
}

#[test]
fn refuses_invalid_artifacts_and_commits() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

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
    let id = daemon.stage(greeter("x"));
    assert_eq!(daemon.stage(greeter("x")), id);

    let missing = "0".repeat(64);
    for (path, artifact) in [
        ("/apps/shop/commit", missing.as_str()),
        ("/apps/shop/commit", "../../shop/deploy/current"),
        ("/apps/nope/commit", id.as_str()),
    ] {
        let (status, body) = daemon.request("POST", path, Some(only_worker("shop", artifact)));
        assert_eq!(status, 404, "{path} {artifact} -> {body}");
    }

    // A Commit takes at least one Worker, and each Worker needs a script
    // name of its own that no service binding reaches past.
    let mut outside = greeter("x");
    outside["config"]["services"] = json!([{ "binding": "OTHER", "service": "elsewhere" }]);
    let outside = daemon.stage(outside);
    let named = |script: &str| json!({ "artifact": id, "script": script });
    for (artifacts, error) in [
        (json!([]), "at least one Worker Artifact"),
        (
            json!([id]),
            "workers[0]: a Worker needs its own script name",
        ),
        (
            json!([named("Greeter")]),
            "\"Greeter\" is not a valid script name",
        ),
        (
            json!([named("greeter"), named("shop"), named("greeter")]),
            "greeter names two Workers",
        ),
        (
            json!([{ "artifact": outside, "script": "shop" }]),
            "Worker shop has a service binding reaching elsewhere",
        ),
        (json!([{ "artifact": id, "script": "x", "extra": 1 }]), ""),
    ] {
        let request = json!({ "workers": artifacts, "defaultScript": "shop" });
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 400, "{artifacts} -> {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(error), "{body}");
    }

    // A config celld refuses fails the Commit with celld's reason.
    let mut refused = greeter("x");
    refused["config"]["routes"] = json!(["shop.test/*"]);
    let refused = daemon.stage(refused);
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &refused)),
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
        signal(self.0, libc::SIGCONT);
    }
}

#[test]
fn status_reports_a_frozen_node_unhealthy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let app = daemon.create_app("lone");
    let nodes = app["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{app}");
    assert_eq!(nodes[0]["id"], "lone.0");
    assert!(daemon.data_dir.join("apps/lone/nodes/0").is_dir());

    let artifact = daemon.stage(identifier());
    commit(&daemon, "lone", &artifact);
    let (status, served) = daemon.app_get("lone", "/");
    assert_eq!(status, 200, "{served}");

    // A Node that stops answering celld's health endpoint is reported
    // unhealthy.
    let frozen = app["nodes"][0]["pid"].as_u64().unwrap() as u32;
    signal(frozen, libc::SIGSTOP);
    let resume = Resume(frozen);
    wait_until("the Node to turn unhealthy", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["nodes"][0]["healthy"] == false).then_some(())
    });

    // Once it answers again, it is healthy and serves again.
    drop(resume);
    wait_until("the Node to turn healthy", NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["nodes"][0]["healthy"] == true).then_some(())
    });
    assert_eq!(daemon.app_get("lone", "/"), (200, served));
}

#[test]
fn deleting_an_app_waits_for_its_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("race");
    let artifact = daemon.stage(greeter("racing"));

    let (committed, deleted) = std::thread::scope(|scope| {
        let committing = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/race/commit",
                Some(only_worker("race", &artifact)),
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
}
