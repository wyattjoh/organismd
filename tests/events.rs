//! The daemon's authenticated latest-value feed, exercised through TCP.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, Ndjson};
use serde_json::{Value, json};

const TOKEN: &str = "test-event-stream-token";

fn connect(daemon: &Daemon) -> Ndjson {
    let address = daemon.remote.expect("TCP API enabled");
    Ndjson::open(address, "/events", TOKEN, Duration::from_secs(4))
}

/// The first snapshot `accept` takes, before the sampling interval passes.
fn snapshot(stream: &mut Ndjson, accept: impl Fn(&Value) -> bool) -> Value {
    let read = stream.until(Duration::from_secs(4), accept);
    read.into_iter().last().unwrap()
}

#[test]
fn events_require_auth_and_push_changes_to_every_subscriber() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );
    assert_eq!(daemon.remote_request("GET", "/events", None, None).0, 401);
    assert_eq!(
        daemon
            .remote_request("GET", "/events", Some("wrong"), None)
            .0,
        401
    );
    let mut first = connect(&daemon);
    assert_eq!(snapshot(&mut first, |_| true)["apps"], json!([]));
    let mut second = connect(&daemon);
    assert_eq!(snapshot(&mut second, |_| true)["apps"], json!([]));
    daemon.create_app("shop");
    for reader in [&mut first, &mut second] {
        let status = snapshot(reader, |status| {
            status["apps"]
                .as_array()
                .is_some_and(|apps| !apps.is_empty())
        });
        assert_eq!(status["apps"][0]["name"], "shop");
    }
    let (code, body) = daemon.request("PATCH", "/apps/shop", Some(json!({"env":{"CHANGED":"1"}})));
    assert_eq!(code, 200, "{body}");
    let changed = snapshot(&mut first, |status| {
        status["apps"][0]["env"] == json!({"CHANGED":"1"})
    });
    assert_eq!(changed["apps"][0]["env"], json!({"CHANGED":"1"}));
    // Reconnection needs no cursor and receives a current complete snapshot.
    drop(first);
    let mut reconnected = connect(&daemon);
    assert_eq!(
        snapshot(&mut reconnected, |status| status["apps"][0]["env"]
            == json!({"CHANGED":"1"}))["apps"][0]["env"],
        json!({"CHANGED":"1"})
    );
    let (code, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(code, 204, "{body}");
    assert_eq!(
        snapshot(&mut reconnected, |status| status["apps"] == json!([]))["apps"],
        json!([])
    );
}

#[test]
fn idle_event_streams_end_without_holding_daemon_shutdown_open() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );
    let mut stream = connect(&daemon);
    snapshot(&mut stream, |_| true);
    assert!(daemon.stop().success());
    let rest = stream.rest();
    assert!(
        rest.ends_with(b"0\r\n\r\n"),
        "the stream terminates its chunked body"
    );
}
