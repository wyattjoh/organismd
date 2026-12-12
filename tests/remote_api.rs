//! The TCP API's bearer tokens and retired Operator entry points.

mod harness;

use harness::{DaemonConfig, Harness};
use serde_json::json;

const TOKEN: &str = "a-test-token-that-is-long-enough";

#[test]
fn the_tcp_api_requires_the_bearer_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );

    let (status, body) = daemon.remote_request("GET", "/status", None, None);
    assert_eq!(status, 401, "{body}");
    let (status, body) = daemon.remote_request("GET", "/status", Some("wrong"), None);
    assert_eq!(status, 401, "{body}");
    let almost = &TOKEN[..TOKEN.len() - 1];
    let (status, body) = daemon.remote_request("GET", "/status", Some(almost), None);
    assert_eq!(status, 401, "{body}");
    // A refused request changes nothing.
    let app = json!({ "name": "shop" });
    let (status, _) = daemon.remote_request("POST", "/apps", Some("wrong"), Some(app.clone()));
    assert_eq!(status, 401);
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);

    let (status, body) = daemon.remote_request("GET", "/status", Some(TOKEN), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["apps"], json!([]));
    // The Organism's id is 32 hex digits, the same on either listener.
    let id = body["id"]
        .as_str()
        .expect("status reports the Organism's id");
    assert!(
        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{id}"
    );
    assert_eq!(daemon.request("GET", "/status", None).1["id"], id);
    let (status, body) = daemon.remote_request("POST", "/apps", Some(TOKEN), Some(app));
    assert_eq!(status, 201, "{body}");

    // The Unix socket stays unauthenticated.
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{body}");
}

/// The environment's token is an optional break-glass admin token (ADR
/// 0016): without it TCP is served to stored API tokens alone, and a blank
/// one admits no one.
#[test]
fn serves_tcp_without_an_environment_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );

    let (status, body) = daemon.remote_request("GET", "/status", Some(""), None);
    assert_eq!(status, 401, "{body}");
    let (status, minted) = daemon.request(
        "POST",
        "/api-tokens",
        Some(json!({ "name": "laptop", "role": "admin" })),
    );
    assert_eq!(status, 201, "{minted}");
    let token = minted["token"].as_str().unwrap();
    let (status, body) = daemon.remote_request("GET", "/status", Some(token), None);
    assert_eq!(status, 200, "{body}");
}

#[test]
fn legacy_operator_route_and_cli_are_removed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    assert_eq!(
        daemon
            .request(
                "POST",
                "/apps/shop/celld",
                Some(json!({ "args": ["diagnose"] }))
            )
            .0,
        404
    );
    for command in ["celld", "queue", "cell", "diagnose"] {
        let output = daemon.organismctl(&[command]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unrecognized subcommand"));
    }
}
