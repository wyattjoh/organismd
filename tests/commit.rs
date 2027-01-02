//! Staging an Artifact, Committing it to an App, and reaching the App's
//! Worker on its Instance's reported port.

mod harness;

use std::time::{Duration, Instant};

use harness::{
    Daemon, DaemonConfig, Harness, TestBucket, counter, greeter, http_get, only_worker,
    process_open_files, process_peak_memory, signal, try_http_get, wait_until,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);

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
    assert_eq!(app["instances"][0]["ready"], true, "{app}");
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
/// entrypoint for RPC, and a `CALLER` binding back to the primary Worker's script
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

/// A primary Worker reaching the member `greeter` by fetch, by RPC on its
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
fn a_primary_reaches_its_member() {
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
/// Worker `greeter`, and every other request to `api`, the primary Worker.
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
fn the_default_worker_keeps_its_durable_objects_across_multi_worker_commits() {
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

    // The default Worker comes last and keeps its Durable Objects when a
    // member joins the Commit.
    let greeter = daemon.stage(greeter("hello"));
    let body = commit(json!([
        { "artifact": greeter, "script": "greeter" },
        { "artifact": api, "script": "api" },
    ]));
    assert_eq!(body["artifact"], api.as_str());
    assert_eq!(count(), (200, "2".to_string()));
    let address = daemon.app_address("shop");
    let response = try_http_get(
        &address,
        "greeter.example.test",
        "/?name=kept",
        Some(INSTANCE_TIMEOUT),
    )
    .unwrap();
    assert_eq!((response.status, response.body.as_str()), (200, "3"));

    // An App generates its own router, so a router Artifact is refused.
    let router = daemon.stage(router());
    let request = json!({
        "workers": [{ "artifact": api, "script": "api" }, { "artifact": router, "router": true }],
        "defaultScript": "api",
    });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("generates its own router"),
        "{body}"
    );
    assert_eq!(count(), (200, "4".to_string()));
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
        let response = try_http_get(&address, host, "/?name=kept", Some(INSTANCE_TIMEOUT)).unwrap();
        (response.status, response.body)
    };

    // The router's `API` binding reaches the Worker `api` by its own
    // script, which also serves every Host naming no Worker.
    let api = daemon.stage(counter());
    let greeter = daemon.stage(greeter("hello"));
    let body = commit(json!({
        "workers": [
            member(&greeter, "greeter"),
            member(&api, "api"),
        ],
        "defaultScript": "api",
    }));
    assert_eq!(body["artifact"], api.as_str());
    assert_eq!(count("greeter.example.test"), (200, "1".to_string()));
    assert_eq!(count("other.example.test"), (200, "2".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["defaultScript"], "api", "{app}");
    let scripts: Vec<&str> = (app["workers"].as_array().unwrap().iter())
        .map(|worker| worker["script"].as_str().unwrap())
        .collect();
    assert_eq!(scripts, ["greeter", "api"], "{app}");

    // Without a router the default script serves every Host, and its
    // Durable Objects stay keyed by its own script.
    commit(json!({ "workers": [member(&api, "api")], "defaultScript": "api" }));
    assert_eq!(count("greeter.example.test"), (200, "3".to_string()));

    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["workers"][0]["script"], "api", "{app}");

    for (request, error) in [
        (
            json!({ "workers": [member(&api, "api")], "defaultScript": "web" }),
            "defaultScript: web names no Worker of this Commit",
        ),
        (
            json!({
                "workers": [member(&api, "api"), member(&greeter, "api")],
                "defaultScript": "api",
            }),
            "workers[1].script: api names two Workers",
        ),
        (
            json!({ "workers": [{ "artifact": api }], "defaultScript": "api" }),
            "invalid Commit request body",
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
    let served = wait_until("the restored App to serve", INSTANCE_TIMEOUT, || {
        try_http_get(&address, &address, "/", Some(INSTANCE_TIMEOUT))
            .ok()
            .filter(|response| response.status == 200)
            .map(|response| response.body)
    });
    assert_eq!(served, "restored");
}

const ACCESS_POLICY: &str =
    r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"#;

fn access_request(member: &str, policy: Value) -> Value {
    json!({
        "defaultScript": "shop",
        "workers": [{
            "artifact": member, "script": "shop",
            "access": { "version": 1, "policyCount": 1, "requiresCaps": true,
                "digest": "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e",
                "policy": policy }
        }]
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
    let request = access_request(&member, json!(ACCESS_POLICY));
    // The generated router replaces the router Artifact, so "missing router"
    // is gone; a legacy policy var in an Artifact is its refusal instead.
    let legacy = first.stage({
        let mut artifact = greeter("legacy");
        artifact["config"]["vars"]["__ORGANISM_ACCESS"] = json!("{}");
        artifact
    });
    let mut missing = request.clone();
    missing["workers"][0]["access"]["policy"] = Value::Null;
    let mut malformed = request.clone();
    malformed["workers"][0]["access"]["policy"] = json!("not JSON");
    let mut legacy_request = request.clone();
    legacy_request["workers"][0]["artifact"] = json!(legacy);
    for (bad, why) in [
        (missing, "missing compiled policy IR"),
        (malformed, "malformed policy IR"),
        (legacy_request, "legacy policy vars are not supported"),
    ] {
        let (code, body) = first.request("POST", "/apps/shop/commit", Some(bad));
        assert_eq!(code, 400, "{body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
    }
    let mut mismatched = request.clone();
    mismatched["workers"][0]["access"]["requiresCaps"] = json!(false);
    let (code, body) = first.request("POST", "/apps/shop/commit", Some(mismatched));
    assert_eq!(code, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("does not match"),
        "{body}"
    );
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
    wait_until(
        "the restored router to refuse HTTP",
        INSTANCE_TIMEOUT,
        || {
            try_http_get(
                &restored.app_address("shop"),
                "shop.test",
                "/",
                Some(Duration::from_secs(1)),
            )
            .ok()
            .filter(|response| response.status == 403)
        },
    );
    restored.stop();

    let unconfined = with_sandbox("none");
    let (_, app) = unconfined.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version);
    assert_eq!(app["instances"], json!([]), "{app}");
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

/// An Artifact's config as it was staged.
fn staged_config(artifact: &Value) -> Value {
    artifact["config"].clone()
}

#[test]
fn an_apps_workers_are_its_committed_artifacts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let greeter_artifact = member_greeter("hello");
    let api_artifact = caller();
    let greeter = daemon.stage(greeter_artifact.clone());
    let api = daemon.stage(api_artifact.clone());
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "workers": [
                { "artifact": greeter, "script": "greeter" },
                { "artifact": api, "script": "api" },
            ],
            "defaultScript": "api",
            "vars": { "ADDED": "by the Commit" },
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
            "durableObjectClasses": [],
            "managedBy": null,
            "owner": null,
            "version": version,
            "workers": [
                {
                    "role": "member",
                    "script": "greeter",
                    "artifact": greeter,
                    "config": staged_config(&greeter_artifact),
                },
                {
                    "role": "primary",
                    "script": "api",
                    "artifact": api,
                    "config": staged_config(&api_artifact),
                },
            ],
        })
    );

    // The App's view lists them, without configs.
    let listed = json!([
        { "role": "member", "script": "greeter", "artifact": greeter },
        { "role": "primary", "script": "api", "artifact": api },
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
            "artifact": api,
            "config": staged_config(&api_artifact),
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
            json!({
                "app": "shop",
                "durableObjectClasses": [],
                "managedBy": null,
                "owner": null,
                "version": null,
                "workers": []
            }),
            json!([])
        )
    );

    // Without a router, the primary Worker is last.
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
                "durableObjectClasses": [],
                "managedBy": null,
                "owner": null,
                "version": version,
                "workers": [
                    {
                        "role": "member",
                        "script": "greeter",
                        "artifact": member,
                        "config": staged_config(&greeter_artifact),
                    },
                    {
                        "role": "primary",
                        "script": "api",
                        "artifact": api,
                        "config": staged_config(&api_artifact),
                    },
                ],
            }),
            json!([
                { "role": "member", "script": "greeter", "artifact": member },
                { "role": "primary", "script": "api", "artifact": api },
            ])
        )
    );

    // A single Worker is the primary Worker.
    let single_artifact = greeter("single");
    let single = first.stage(single_artifact.clone());
    let version = commit(&first, "shop", &single);
    assert_eq!(
        workers(&first),
        (
            json!({
                "app": "shop",
                "durableObjectClasses": [],
                "managedBy": null,
                "owner": null,
                "version": version,
                "workers": [{
                    "role": "primary",
                    "script": "shop",
                    "artifact": single,
                    "config": staged_config(&single_artifact),
                }],
            }),
            json!([{ "role": "primary", "script": "shop", "artifact": single }])
        )
    );
    first.stop();
}

#[test]
fn an_apps_configs_are_read_from_the_bucket_once() {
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
    daemon.create_app("shop");
    let read = |path: &str| daemon.request("GET", &format!("/apps/shop/{path}"), None);
    let reads = format!("GET /{}/_organism/artifacts/", bucket.name);

    let old_artifact = greeter("hello v1");
    let old = daemon.stage(old_artifact.clone());
    commit(&daemon, "shop", &old);
    // The first answer takes a read of the bucket, which keeps no failure.
    proxy.refuse_matching(Some(&reads));
    let (status, body) = read("workers");
    assert_eq!(status, 500, "{body}");
    assert!(proxy.refused_matches() > 0);
    proxy.refuse_matching(None);
    let (status, first) = read("workers");
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["workers"][0]["config"], staged_config(&old_artifact));

    // Nothing asks the bucket for an unchanged App's Artifacts again.
    proxy.refuse_matching(Some(&reads));
    assert_eq!(read("workers"), (200, first));
    let (status, body) = read("config");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["config"], staged_config(&old_artifact));
    assert_eq!(proxy.refused_matches(), 0);
    proxy.refuse_matching(None);

    // The next Commit's config shows at once.
    let new_artifact = greeter("hello v2");
    let new = daemon.stage(new_artifact.clone());
    commit(&daemon, "shop", &new);
    let (status, body) = read("workers");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["workers"][0]["artifact"], new.as_str());
    assert_eq!(body["workers"][0]["config"], staged_config(&new_artifact));

    // That Commit dropped the first config, so a Commit back to it reads it
    // again, and fails while its Artifact is missing.
    commit(&daemon, "shop", &old);
    let key = format!("_organism/artifacts/{old}.json");
    let stored = bucket.get(&key).expect("the Artifact is stored");
    bucket.delete(&key);
    for path in ["workers", "config"] {
        let (status, body) = read(path);
        assert_eq!(status, 500, "{path}: {body}");
    }
    bucket.put(&key, &stored);
    let (status, body) = read("workers");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["workers"][0]["config"], staged_config(&old_artifact));

    // An App whose delete waits on its cleanup keeps no config, old or new.
    let cleanup = "prefix=shop%2F";
    proxy.refuse_matching_either(cleanup, &reads);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{body}");
    assert_eq!(read("workers").0, 500);
    proxy.refuse_matching(Some(cleanup));
    assert_eq!(read("workers").0, 200);
    proxy.refuse_matching_either(cleanup, &reads);
    assert_eq!(read("workers").0, 500);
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
    // A list of the fields in order, which an object must name instead.
    let whole = greeter("x");
    let listed = json!([whole["module"], [], whole["config"]]);
    for artifact in [escaping, reserved, json!({ "config": {} }), listed] {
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

    // An Artifact whose Worker workerd cannot load fails the Commit and
    // leaves the App uncommitted.
    let mut broken = greeter("x");
    broken["module"]["content"] = "export default {".into();
    let broken = daemon.stage(broken);
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &broken)),
    );
    assert!(status >= 400, "{status}: {body}");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], Value::Null);
}

/// A Commit of `count` Workers, `w0` and on, that all name `artifact`, with
/// `w0` as the default.
fn repeated(artifact: &str, count: usize) -> Value {
    let workers: Vec<Value> = (0..count)
        .map(|index| member(artifact, &format!("w{index}")))
        .collect();
    json!({ "workers": workers, "defaultScript": "w0" })
}

const MAX_VARS_BYTES: usize = 8 * 1024 * 1024;

#[test]
fn a_commit_at_its_limits_succeeds_and_one_past_them_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let id = daemon.stage(greeter("hello"));
    let commit = |request: Value| daemon.request("POST", "/apps/shop/commit", Some(request));

    // 64 Workers, each with a Service, and vars that come to 8 MiB once each
    // Worker has them, counting the var's name.
    let mut full = repeated(&id, 64);
    for worker in full["workers"].as_array_mut().unwrap() {
        worker["service"] = json!({});
    }
    let value = "x".repeat(MAX_VARS_BYTES / 64 - "BIG".len());
    full["vars"] = json!({ "BIG": value });
    let (status, body) = commit(full.clone());
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    let version = body["version"].clone();
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".to_string()));

    let mut vars = full.clone();
    vars["vars"]["BIG"] = format!("{value}x").into();
    let mut services = repeated(&id, 65);
    for worker in services["workers"].as_array_mut().unwrap() {
        worker["service"] = json!({});
    }
    let mut hostnames = repeated(&id, 2);
    for (index, count) in [(0, 64), (1, 1)] {
        let names: Vec<String> = (0..count)
            .map(|name| format!("h{index}-{name}.example.com"))
            .collect();
        hostnames["workers"][index]["public"] = json!({ "hostnames": names });
    }
    let mut tags = repeated(&id, 2);
    let names: Vec<String> = (0..17).map(|name| format!("tag:t{name}")).collect();
    tags["workers"][1]["service"] = json!({ "tags": names });
    // An unstaged Artifact answers 404 once it is looked up, so a 400 shows
    // the limits come first.
    let unstaged = repeated(&"0".repeat(64), 65);
    for (request, field, limit) in [
        (repeated(&id, 65), "workers:", "at most 64 Workers"),
        (unstaged, "workers:", "at most 64 Workers"),
        (services, "workers[].service:", "at most 64 Services"),
        (
            hostnames,
            "workers[].public.hostnames:",
            "at most 64 public hostnames",
        ),
        (tags, "workers[1].service.tags:", "at most 16 tags"),
        (vars, "vars:", "at most 8388608 bytes"),
    ] {
        let (status, body) = commit(request);
        assert_eq!(status, 400, "{field} {limit} -> {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.starts_with(field), "{field} -> {body}");
        assert!(message.contains(limit), "{limit} -> {body}");
    }
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], version, "a refused Commit changes nothing");
}

#[test]
fn an_artifact_several_workers_name_is_loaded_once() {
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
    daemon.create_app("shop");
    let first = daemon.stage(greeter("first"));
    let second = daemon.stage(greeter("second"));

    // The proxy lets one read of the Artifact through and refuses the next.
    let read = |id: &str| format!("_organism/artifacts/{id}.json");
    let commit = |id: &str| {
        proxy.refuse_after_matching(&read(id), 1);
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(id, 8)));
        assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
        assert_eq!(proxy.refused_matches(), 1);
    };
    commit(&first);
    // The Roll's previous Commit names the Artifact too.
    commit(&first);
    commit(&second);
    assert_eq!(daemon.app_get("shop", "/"), (200, "second".to_string()));

    proxy.refuse_after_matching(&read(&second), 1);
    let (status, body) = daemon.request("GET", "/apps/shop/workers", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(proxy.refused_matches(), 1);
    let workers = body["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 8, "{body}");
    for worker in workers {
        assert_eq!(worker["config"], staged_config(&greeter("second")));
    }
}

/// Rewrites the App `shop`'s stored record to have committed `deployed`.
fn record_commit(bucket: &TestBucket, deployed: Value) {
    let key = "_organism/apps/shop.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).expect("shop's record")).unwrap();
    record["deployed"] = deployed;
    bucket.put(key, &record.to_string());
}

#[test]
fn an_app_over_the_commit_limits_restores_and_rolls() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let id = daemon.stage(greeter("hello"));
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(&id, 1)));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    daemon.stop();

    // An App committed before the limits: over each of them.
    let mut over = repeated(&id, 65);
    over["vars"] = json!({ "BIG": "x".repeat(MAX_VARS_BYTES / 64) });
    let tags: Vec<String> = (0..17).map(|name| format!("tag:t{name}")).collect();
    for (index, worker) in over["workers"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        worker["service"] = json!({ "tags": tags });
        worker["public"] = json!({ "hostnames": [format!("h{index}.example.com")] });
    }
    record_commit(&bucket, over.clone());

    let daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".to_string()));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["workers"].as_array().unwrap().len(), 65, "{app}");

    // A settings change Rolls the same Commit, so it isn't refused either.
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".to_string()));

    // Its next Commit is held to them.
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(over));
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(&id, 64)));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

const MAX_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

/// Stages `artifact` with its D1 migration padded until organismd stores it
/// in `bytes`, and returns its id. A migration isn't part of the App Config,
/// so an Instance starts on it fast.
fn stage_of(daemon: &Daemon, bucket: &TestBucket, artifact: &Value, bytes: usize) -> String {
    let padded = |pad: usize| {
        let mut artifact = artifact.clone();
        artifact["d1Migrations"][0]["content"] = format!("--{}", "x".repeat(pad)).into();
        daemon.stage(artifact)
    };
    let stored = |id: &str| {
        let key = format!("_organism/artifacts/{id}.json");
        bucket.get_bytes(&key).expect("the staged Artifact").len()
    };
    let id = padded(bytes - stored(&padded(0)));
    assert_eq!(stored(&id), bytes);
    id
}

#[test]
fn a_commits_artifacts_are_bounded_once_for_each_worker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let id = daemon.stage(greeter("hello"));
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(&id, 1)));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());

    // Refused for its service binding only once every Artifact is read, so
    // the refusal shows that a Commit at the limit gets past it.
    let each = MAX_ARTIFACT_BYTES / 32;
    let mut unbound = sized(1, 1, 0, 0);
    unbound["config"]["services"] = json!([{ "binding": "OUT", "service": "elsewhere" }]);
    let full = stage_of(&daemon, &bucket, &unbound, each);
    let more = stage_of(&daemon, &bucket, &unbound, each + 1);
    let mut past = repeated(&full, 32);
    past["workers"][31]["artifact"] = more.into();
    for (request, error) in [
        (repeated(&full, 32), "which this Commit doesn't deploy"),
        (
            past,
            "workers[].artifact: a Commit takes at most 268435456 bytes of Artifacts",
        ),
    ] {
        let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(request));
        assert_eq!(status, 400, "{body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(error), "{error} -> {body}");
    }

    // An App that committed more before the limit restores and Rolls.
    let over = repeated(&stage_of(&daemon, &bucket, &sized(1, 1, 0, 0), each), 33);
    daemon.stop();
    record_commit(&bucket, over.clone());
    let daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    assert_eq!(daemon.app_get("shop", "/"), (200, "sized".to_string()));
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(over));
    assert_eq!(status, 400, "{body}");
}

/// How long the API may take to answer while oversized Commits are refused.
/// Decoding a body of the largest size takes a debug build a while.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn oversized_commits_leave_the_daemon_answering() {
    const RUNTIME_THREADS: usize = 2;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            env: vec![("TOKIO_WORKER_THREADS".into(), RUNTIME_THREADS.to_string())],
            ..DaemonConfig::default()
        },
    );
    // Just under the API's 2 MB limit for a Commit body.
    let workers = repeated("", 30_000);
    let hostnames: Vec<String> = (0..150_000).map(|name| format!("h{name}")).collect();
    let mut hosts = repeated("", 1);
    hosts["workers"][0]["public"] = json!({ "hostnames": hostnames });

    for (field, request) in [
        ("workers[].public.hostnames:", hosts),
        ("workers:", workers),
    ] {
        // One Commit per runtime thread, each to an App of its own, since an
        // App takes one Commit at a time.
        let apps: Vec<String> = (0..RUNTIME_THREADS)
            .map(|app| format!("app{app}"))
            .collect();
        for app in &apps {
            daemon.create_app(app);
        }
        std::thread::scope(|scope| {
            let commits: Vec<_> = (apps.iter())
                .map(|app| {
                    let (daemon, request) = (&daemon, request.clone());
                    scope.spawn(move || {
                        daemon.request("POST", &format!("/apps/{app}/commit"), Some(request))
                    })
                })
                .collect();
            while !commits.iter().all(|commit| commit.is_finished()) {
                let asked = Instant::now();
                let (status, _) = daemon.request("GET", "/status", None);
                assert_eq!(status, 200);
                assert!(
                    asked.elapsed() < ANSWER_TIMEOUT,
                    "{field} the API took {:?}",
                    asked.elapsed()
                );
            }
            for commit in commits {
                let (status, body) = commit.join().unwrap();
                assert_eq!(status, 400, "{body}");
                assert!(body["error"].as_str().unwrap().starts_with(field), "{body}");
            }
        });
        for app in &apps {
            let (status, body) = daemon.request("DELETE", &format!("/apps/{app}"), None);
            assert_eq!(status, 204, "{body}");
        }
    }
}

const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// The smallest wasm module, in base64.
const EMPTY_WASM: &str = "AGFzbQEAAAA=";

/// A Worker answering "sized" that declares `databases` D1 databases sharing
/// one directory of `migrations` files, `wasm` modules and `classes` Durable
/// Object classes.
fn sized(databases: usize, migrations: usize, wasm: usize, classes: usize) -> Value {
    let each =
        |count: usize, entry: fn(usize) -> Value| -> Vec<Value> { (0..count).map(entry).collect() };
    let code: String = (0..classes)
        .map(|class| format!("export class C{class} {{}}\n"))
        .collect();
    json!({
        "module": {
            "name": "worker.js",
            "content": format!("{code}export default {{ fetch() {{ return new Response('sized'); }} }};"),
        },
        "wasm": each(wasm, |index| json!({ "name": format!("m{index}.wasm"), "content": EMPTY_WASM })),
        "config": {
            "compatibility_date": "2026-09-01",
            "d1_databases": each(databases, |index| {
                json!({ "binding": format!("DB{index}"), "database_name": format!("db{index}") })
            }),
            "durable_objects": { "bindings": each(classes, |index| {
                json!({ "name": format!("DO{index}"), "class_name": format!("C{index}") })
            }) },
        },
        "d1Migrations": each(migrations, |index| {
            json!({ "name": format!("migrations/{index}_n.sql"), "content": "" })
        }),
    })
}

/// `artifact` with a var that makes its config `bytes` long.
fn with_config_of(mut artifact: Value, bytes: usize) -> Value {
    artifact["config"]["vars"] = json!({ "PAD": "" });
    let pad = bytes - artifact["config"].to_string().len();
    artifact["config"]["vars"]["PAD"] = "x".repeat(pad).into();
    artifact
}

#[test]
fn an_artifact_at_its_limits_stages_and_one_past_them_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    let full = with_config_of(sized(32, 1000, 64, 256), MAX_CONFIG_BYTES);
    daemon.stage(full);
    // Several bindings may name one class.
    let mut rebound = sized(0, 0, 0, 256);
    let bindings = rebound["config"]["durable_objects"]["bindings"]
        .as_array_mut()
        .unwrap();
    bindings.push(json!({ "name": "AGAIN", "class_name": "C0" }));
    daemon.stage(rebound);

    let staged = bucket.keys("_organism/artifacts");
    for (artifact, field, limit) in [
        (
            sized(33, 0, 0, 0),
            "config.d1_databases:",
            "at most 32 D1 databases",
        ),
        (
            sized(1, 1001, 0, 0),
            "d1Migrations:",
            "at most 1000 D1 migrations",
        ),
        (sized(0, 0, 65, 0), "wasm:", "at most 64 wasm modules"),
        (
            sized(0, 0, 0, 257),
            "config.durable_objects.bindings:",
            "at most 256 Durable Object classes",
        ),
        (
            with_config_of(sized(0, 0, 0, 0), MAX_CONFIG_BYTES + 1),
            "config:",
            "at most 1048576 bytes",
        ),
    ] {
        let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
        assert_eq!(status, 400, "{field} {limit} -> {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.starts_with(field), "{field} -> {body}");
        assert!(message.contains(limit), "{limit} -> {body}");
    }
    assert_eq!(bucket.keys("_organism/artifacts"), staged);
}

#[test]
fn an_artifact_over_the_limits_restores_and_rolls() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let small = daemon.stage(greeter("hello"));
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(&small, 1)));
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    daemon.stop();

    // An App committed before the limits: over each of them. organismd reads
    // a stored Artifact by its id alone, so any id will do.
    let over = with_config_of(sized(33, 1001, 65, 257), MAX_CONFIG_BYTES + 1);
    let id = "a".repeat(64);
    bucket.put(&format!("_organism/artifacts/{id}.json"), &over.to_string());
    record_commit(&bucket, repeated(&id, 1));
    let key = "_organism/apps/shop.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let keys: serde_json::Map<String, Value> = (0..257)
        .map(|class| {
            let held = format!("2:w0:C{class}");
            let unique = format!("cells:v1:{held}");
            (held, unique.into())
        })
        .collect();
    record["classKeys"] = keys.into();
    bucket.put(key, &record.to_string());

    let daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    assert_eq!(daemon.app_get("shop", "/"), (200, "sized".to_string()));
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(daemon.app_get("shop", "/"), (200, "sized".to_string()));

    // Its next deploy stages an Artifact, which is held to them.
    let (status, body) = daemon.request("POST", "/artifacts", Some(over));
    assert_eq!(status, 400, "{body}");
    daemon.commit_artifact("shop", greeter("smaller"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "smaller".to_string()));
}

/// workerd holds about five files for each Durable Object class while it
/// starts, so an App at the class limit needs more than the usual soft limit.
#[test]
fn an_app_at_the_class_limit_starts_under_a_low_soft_limit_on_open_files() {
    const HARD: u64 = 4096;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            open_files: Some((1024, HARD)),
            ..DaemonConfig::default()
        },
    );
    if cfg!(target_os = "linux") {
        assert_eq!(process_open_files(daemon.pid()), Some((1024, HARD)));
    }
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sized(0, 0, 0, 256));
    assert_eq!(daemon.app_get("shop", "/"), (200, "sized".to_string()));

    if cfg!(target_os = "linux") {
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        let pid = app["instances"][0]["pid"].as_u64().expect("the pid") as u32;
        assert_eq!(process_open_files(pid), Some((HARD, HARD)));
        assert_eq!(process_open_files(daemon.pid()), Some((1024, HARD)));
    }
}

#[test]
fn a_failed_start_names_a_low_hard_limit_on_open_files() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            open_files: Some((1024, 1024)),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let id = daemon.stage(sized(0, 0, 0, 256));
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(repeated(&id, 1)));
    assert_eq!(status, 500, "{body}\n{}", daemon.logs());
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("only 1024 open files"), "{body}");
    // A smaller App still starts.
    daemon.commit_artifact("shop", greeter("smaller"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "smaller".to_string()));
}

#[test]
fn an_oversized_artifact_is_refused_without_stalling_the_daemon() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    // Checking each entry against every earlier one would take minutes.
    const ENTRIES: usize = 100_000;
    let wasm: Vec<Value> = (0..ENTRIES)
        .map(|index| json!({ "name": format!("{index}.wasm"), "content": "" }))
        .collect();
    let mut modules = greeter("x");
    modules["wasm"] = wasm.into();
    let migrations: Vec<Value> = (0..ENTRIES)
        .map(|index| json!({ "name": format!("migrations/{index}.sql"), "content": "" }))
        .collect();
    let mut files = sized(1, 0, 0, 0);
    files["d1Migrations"] = migrations.into();
    for (artifact, field) in [
        (modules, "wasm:"),
        (files, "d1Migrations:"),
        (sized(ENTRIES, 0, 0, 0), "config:"),
    ] {
        let asked = Instant::now();
        let (status, body) = daemon.request("POST", "/artifacts", Some(artifact));
        assert_eq!(status, 400, "{body}");
        assert!(body["error"].as_str().unwrap().starts_with(field), "{body}");
        assert!(
            asked.elapsed() < ANSWER_TIMEOUT,
            "{field} the API took {:?}",
            asked.elapsed()
        );
    }
}

#[test]
fn an_oversized_config_is_refused_without_growing_the_daemon() {
    const MIB: u64 = 1024 * 1024;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);

    // Decoded, each small object costs far more memory than its text.
    let mut objects = greeter("x");
    let before = process_peak_memory(daemon.pid()).unwrap();
    objects["config"]["nested"] = vec![json!({ "a": 0 }); 1_500_000].into();
    let (status, body) = daemon.request("POST", "/artifacts", Some(objects));
    let grown = process_peak_memory(daemon.pid()).unwrap() - before;
    assert!(grown < 128 * MIB, "organismd grew by {} MiB", grown / MIB);
    assert_eq!(status, 400, "{body}");
}

/// A Worker that answers with an id it picks on its first request, so
/// responses tell apart the Instances that served them.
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
    daemon.create_app("lone");
    let artifact = daemon.stage(identifier());
    commit(&daemon, "lone", &artifact);
    let (status, served) = daemon.app_get("lone", "/");
    assert_eq!(status, 200, "{served}");
    let (_, app) = daemon.request("GET", "/apps/lone", None);
    let nodes = app["instances"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{app}");

    // An Instance that stops answering its health probe is reported unhealthy.
    let frozen = app["instances"][0]["pid"].as_u64().unwrap() as u32;
    signal(frozen, libc::SIGSTOP);
    let resume = Resume(frozen);
    wait_until("the Instance to turn unhealthy", INSTANCE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["instances"][0]["ready"] == false).then_some(())
    });

    // Once it answers again, it is healthy and serves again.
    drop(resume);
    wait_until("the Instance to turn healthy", INSTANCE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/lone", None);
        (app["instances"][0]["ready"] == true).then_some(())
    });
    assert_eq!(daemon.app_get("lone", "/"), (200, served));
}

#[test]
fn deleting_an_app_waits_for_its_commit() {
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
    daemon.create_app("race");
    let artifact = daemon.stage(greeter("racing"));
    // Pause the Commit once it has begun reading its Artifact.
    proxy.hold_first_response_matching(&format!(
        "GET /{}/_organism/artifacts/{artifact}.json",
        bucket.name
    ));

    let (committed, deleted) = std::thread::scope(|scope| {
        let committing = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/race/commit",
                Some(only_worker("race", &artifact)),
            )
        });
        wait_until("the Commit to start", INSTANCE_TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        let deleting = scope.spawn(|| daemon.request("DELETE", "/apps/race", None));
        std::thread::sleep(Duration::from_millis(500));
        proxy.forward_held_response();
        (committing.join().unwrap(), deleting.join().unwrap())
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
