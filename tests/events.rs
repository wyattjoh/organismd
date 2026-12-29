//! The daemon's authenticated latest-value feed, exercised through TCP.

mod harness;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Mints a stored observer token over the Unix socket, answering its id and
/// value.
fn observer(daemon: &Daemon, name: &str, expires_at: Option<u64>) -> (String, String) {
    let body = json!({ "name": name, "role": "observer", "expiresAt": expires_at });
    let (status, minted) = daemon.request("POST", "/api-tokens", Some(body));
    assert_eq!(status, 201, "mint {name}: {minted}");
    let field = |field: &str| minted[field].as_str().unwrap().to_string();
    (field("id"), field("token"))
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis() as u64
}

#[test]
fn a_tokens_event_streams_end_once_it_is_revoked_or_expires() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );
    let address = daemon.remote.expect("TCP API enabled");
    let read_timeout = Duration::from_secs(8);
    let open = |token: &str| {
        let mut stream = Ndjson::open(address, "/events", token, read_timeout);
        snapshot(&mut stream, |_| true);
        stream
    };
    let (revoked_id, revoked) = observer(&daemon, "revoked", None);
    let (_, kept) = observer(&daemon, "kept", Some(now_ms() + 3_600_000));
    let mut ending = [open(&revoked), open(&revoked)];
    let mut local = Ndjson::open_local(&daemon.socket, "/events", read_timeout);
    let mut lasting = [open(&kept), open(TOKEN)];

    let (status, body) = daemon.request("DELETE", &format!("/api-tokens/{revoked_id}"), None);
    assert_eq!(status, 204, "{body}");
    // Every stream the token opened ends, sooner than the next sample.
    for stream in &mut ending {
        stream.finish_within(Duration::from_secs(3));
    }

    let expires_at = now_ms() + 3_000;
    let (_, expiring) = observer(&daemon, "expiring", Some(expires_at));
    let mut expiring = open(&expiring);
    expiring.finish_within(Duration::from_secs(6));
    let ended = now_ms();
    assert!(
        (expires_at..expires_at + 2_000).contains(&ended),
        "expired at {expires_at}, ended at {ended}"
    );

    // Another token's, the break-glass token's and the Unix socket's go on.
    daemon.create_app("shop");
    for stream in lasting.iter_mut().chain([&mut local]) {
        snapshot(stream, |status| status["apps"][0]["name"] == "shop");
    }
}
