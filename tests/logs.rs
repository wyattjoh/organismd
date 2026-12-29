//! An App's live Instance output, `GET /apps/{name}/logs`, exercised through TCP
//! against a real Instance.

mod harness;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness::{Daemon, DaemonConfig, Harness, Ndjson, try_http_get};
use serde_json::{Value, json};

/// A Worker logging each request's path at the level its `level` query
/// parameter names.
fn logger() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  fetch(request) {
    const url = new URL(request.url);
    const level = url.searchParams.get("level") ?? "log";
    console[level](`saw ${url.pathname}`);
    return new Response("logged");
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// Mints a stored token over the Unix socket.
fn mint(daemon: &Daemon, body: Value) -> String {
    let (status, minted) = daemon.request("POST", "/api-tokens", Some(body.clone()));
    assert_eq!(status, 201, "mint {body}: {minted}");
    minted["token"].as_str().unwrap().to_string()
}

/// Asks the App's Instance for `path`, which the Worker logs.
fn visit(daemon: &Daemon, path: &str) {
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", app["port"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match try_http_get(&address, "shop", path, Some(Duration::from_secs(5))) {
            Ok(response) if response.status == 200 => return,
            outcome => assert!(
                Instant::now() < deadline,
                "GET {path} never succeeded: {outcome:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Opens the log stream at `path` with `token`.
fn follow(daemon: &Daemon, token: &str, path: &str) -> Ndjson {
    let address = daemon.remote.expect("TCP API enabled");
    Ndjson::open(address, path, token, Duration::from_secs(10))
}

/// Every line the stream at `path` holds until the App is deleted and the
/// stream ends.
fn lines_until_deleted(daemon: &Daemon, token: &str, path: &str) -> Vec<Value> {
    let mut stream = follow(daemon, token, path);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    let mut lines = Vec::new();
    while let Some(line) = stream.next_value() {
        lines.push(line);
    }
    lines
}

#[test]
fn logs_follow_to_whoever_may_read_the_app_and_end_with_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", logger());
    let observer = mint(&daemon, json!({ "name": "console", "role": "observer" }));
    let outsider = mint(
        &daemon,
        json!({
            "name": "blog-ci",
            "role": "deploy",
            "scope": { "stack": "blog", "stages": ["prod"], "allow": [] },
        }),
    );

    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shop/logs", None, None)
            .0,
        401
    );
    // The App is managed by no stack, so no deploy token's Scope reaches it.
    let (status, body) = daemon.remote_request("GET", "/apps/shop/logs", Some(&outsider), None);
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/nowhere/logs", Some(&observer), None)
            .0,
        404
    );

    // KNOWN LIMITATION (INFRA-483): workerd Instances' output isn't captured
    // yet, so a Worker's lines never reach the stream. When capture lands,
    // replace this with the backlog and live-line assertions: the line's
    // `level`, `stream`, `worker` and `ts`.
    visit(&daemon, "/before?level=error");
    let lines = lines_until_deleted(&daemon, &observer, "/apps/shop/logs");
    assert!(
        lines.iter().all(|line| line["message"] != "saw /before"),
        "capture arrived; update this test: {lines:?}"
    );
}

/// The anchor `shop` calls its member `shop-api`.
fn anchor() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    await (await env.API.fetch(request)).text();
    return new Response("done");
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [{ "binding": "API", "service": "shop-api" }],
        },
    })
}

#[test]
fn a_workers_log_view_checks_its_query() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let api = daemon.stage(logger());
    let anchor = daemon.stage(anchor());
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "workers": [
                { "artifact": api, "script": "shop-api", "service": null, "public": null },
                { "artifact": anchor, "script": "shop", "service": null, "public": null },
            ],
            "defaultScript": "shop",
        })),
    );
    assert_eq!(status, 200, "commit: {body}");
    let observer = mint(&daemon, json!({ "name": "console", "role": "observer" }));

    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shop/logs?tail=lots", Some(&observer), None)
            .0,
        400
    );
    // A Worker the App doesn't have is gone for good, so a follower stops.
    let (status, body) = daemon.remote_request(
        "GET",
        "/apps/shop/logs?worker=shop-old",
        Some(&observer),
        None,
    );
    assert_eq!(status, 404, "{body}");
    // Each Worker the Commit deployed, and `tail`, open a view.
    let mut streams = [
        "/apps/shop/logs?worker=shop",
        "/apps/shop/logs?worker=shop-api&tail=2",
    ]
    .map(|path| follow(&daemon, &observer, path));
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    for stream in &mut streams {
        stream.finish();
    }
}

#[test]
fn every_principal_meets_the_scope_check_before_the_query_is_read() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    let deploy = |name: &str, stack: &str| {
        let scope = json!({ "stack": stack, "stages": ["prod"], "allow": ["create"] });
        mint(
            &daemon,
            json!({ "name": name, "role": "deploy", "scope": scope }),
        )
    };
    let (inside, outside) = (deploy("shop-ci", "shop"), deploy("blog-ci", "blog"));
    // The App is managed by the `shop` stack's `prod` stage.
    let (status, lease) = daemon.remote_request(
        "POST",
        "/state/stacks/shop/stages/prod/lease",
        Some(&inside),
        Some(json!({ "holder": "a test deploy" })),
    );
    assert_eq!(status, 201, "{lease}");
    let lease = lease["token"].as_str().unwrap();
    let headers = [
        ("Organism-Stack-Lease", lease),
        ("Organism-Stack", "shop"),
        ("Organism-Stage", "prod"),
    ];
    let (status, body) = daemon.remote_request_with(
        "POST",
        "/apps",
        Some(&inside),
        &headers,
        Some(json!({ "name": "shop" })),
    );
    assert_eq!(status, 201, "{body}");

    // A deploy token whose Scope reaches the App follows its logs.
    let address = daemon.remote.expect("TCP API enabled");
    drop(Ndjson::open(
        address,
        "/apps/shop/logs?tail=0",
        &inside,
        Duration::from_secs(10),
    ));
    let (status, body) =
        daemon.remote_request("GET", "/apps/shop/logs?worker=nope", Some(&inside), None);
    assert_eq!(status, 404, "{body}");
    // One whose Scope doesn't is refused before its query is read, so a bad
    // `tail` or an unknown `worker` tells it nothing.
    for path in [
        "/apps/shop/logs",
        "/apps/shop/logs?tail=lots",
        "/apps/shop/logs?worker=nope",
    ] {
        let (status, body) = daemon.remote_request("GET", path, Some(&outside), None);
        assert_eq!(status, 403, "{path}: {body}");
    }
    // An admin, on the socket, reaches the query.
    let (status, body) = daemon.request("GET", "/apps/shop/logs?worker=nope", None);
    assert_eq!(status, 404, "{body}");
}

#[test]
fn a_tokens_log_streams_end_once_it_is_revoked_or_expires() {
    const BREAK_GLASS: &str = "test-log-stream-token";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(BREAK_GLASS.to_string()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let path = "/apps/shop/logs";
    // The App logs nothing, so each stream sits idle until something ends it.
    let open = |token: &str| {
        let address = daemon.remote.expect("TCP API enabled");
        Ndjson::open(address, path, token, Duration::from_secs(1))
    };
    let observer = |name: &str| json!({ "name": name, "role": "observer" });
    let (status, revoked) = daemon.request("POST", "/api-tokens", Some(observer("revoked")));
    assert_eq!(status, 201, "{revoked}");
    let kept = mint(&daemon, observer("kept"));
    let mut ending = open(revoked["token"].as_str().unwrap());
    let mut lasting = [
        open(&kept),
        open(BREAK_GLASS),
        Ndjson::open_local(&daemon.socket, path, Duration::from_secs(1)),
    ];
    assert!(ending.idles(), "the stream is open until the revocation");

    let id = revoked["id"].as_str().unwrap();
    let (status, body) = daemon.request("DELETE", &format!("/api-tokens/{id}"), None);
    assert_eq!(status, 204, "{body}");
    ending.finish();

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let mut expiring = observer("expiring");
    expiring["expiresAt"] = json!(now.as_millis() as u64 + 2_500);
    let mut expiring = open(&mint(&daemon, expiring));
    assert!(expiring.idles(), "the stream is open until the expiry");
    let deadline = Instant::now() + Duration::from_secs(4);
    while expiring.idles() {
        assert!(Instant::now() < deadline, "the stream outlived its token");
    }
    expiring.finish();

    for stream in &mut lasting {
        assert!(stream.idles(), "a stream of no ended token goes on");
    }
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    for stream in &mut lasting {
        stream.finish();
    }
}
