//! The daemon's authenticated latest-value feed, exercised through TCP.

mod harness;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness};
use serde_json::{Value, json};

const TOKEN: &str = "test-event-stream-token";

fn connect(daemon: &Daemon) -> BufReader<TcpStream> {
    let address = daemon.remote.expect("TCP API enabled");
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        socket,
        "GET /events HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
    )
    .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("200"), "{line}");
    loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "response ended before its headers"
        );
        if line == "\r\n" {
            break;
        }
    }
    reader
}

fn snapshot(reader: &mut BufReader<TcpStream>, accept: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut pending = Vec::new();
    loop {
        assert!(
            Instant::now() < deadline,
            "event did not arrive before the sampling interval"
        );
        let mut size = String::new();
        reader.read_line(&mut size).unwrap();
        let size = usize::from_str_radix(size.trim().split(';').next().unwrap(), 16).unwrap();
        assert!(size > 0, "stream ended");
        let mut chunk = vec![0; size + 2];
        reader.read_exact(&mut chunk).unwrap();
        pending.extend_from_slice(&chunk[..size]);
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let value: Value = serde_json::from_slice(&pending[..end]).unwrap();
            pending.drain(..=end);
            if accept(&value) {
                return value;
            }
        }
    }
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
    let (code, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({"name":"shop","hosts":["shop.test"]})),
    );
    assert_eq!(code, 201, "{body}");
    for reader in [&mut first, &mut second] {
        let status = snapshot(reader, |status| {
            status["apps"]
                .as_array()
                .is_some_and(|apps| !apps.is_empty())
        });
        assert_eq!(status["apps"][0]["name"], "shop");
    }
    let (code, body) = daemon.request("PATCH", "/apps/shop", Some(json!({"hosts":["new.test"]})));
    assert_eq!(code, 200, "{body}");
    let changed = snapshot(&mut first, |status| {
        status["apps"][0]["hosts"] == json!(["new.test"])
    });
    assert_eq!(changed["apps"][0]["hosts"], json!(["new.test"]));
    // Reconnection needs no cursor and receives a current complete snapshot.
    drop(first);
    let mut reconnected = connect(&daemon);
    assert_eq!(
        snapshot(&mut reconnected, |status| status["apps"][0]["hosts"]
            == json!(["new.test"]))["apps"][0]["hosts"],
        json!(["new.test"])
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
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(
        rest.ends_with(b"0\r\n\r\n"),
        "the stream terminates its chunked body"
    );
}
