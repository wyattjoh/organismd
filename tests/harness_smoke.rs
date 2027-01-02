mod harness;

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use harness::{Cut, DaemonConfig, Harness, bucket_exists, wait_until};

#[test]
fn harness_provides_isolated_bucket() {
    let harness = Harness::start();

    let first = harness.bucket();
    let second = harness.bucket();
    assert_ne!(first.name, second.name);
    assert!(first.exists());
    assert!(second.exists());

    let name = first.name.clone();
    drop(first);
    assert!(!bucket_exists(&name));
}

#[test]
fn harness_daemon_uses_the_selected_sandbox_mode() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, DaemonConfig::default());

    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sandbox"]["mode"], harness::sandbox_mode(), "{body}");
    assert_eq!(body["limits"]["mode"], "none", "{body}");
    assert!(
        daemon
            .logs()
            .contains("Instances run without cgroup memory ceilings")
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn daemon_refuses_cgroup_mode_without_linux_delegation() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            limits_mode: Some("cgroup".into()),
            ..DaemonConfig::default()
        },
    );
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("cgroup v2 is available only on Linux"),
        "{error}"
    );
}

#[test]
fn app_requests_refuse_retired_placement_weight() {
    use serde_json::json;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    for weight in [json!(2), json!(null)] {
        let (code, error) = daemon.request(
            "POST",
            "/apps",
            Some(json!({"name":"retired", "placementWeight":weight})),
        );
        assert_eq!(code, 400, "{error}");
        assert!(error.to_string().contains("placementWeight"), "{error}");
    }
    daemon.create_app("shop");
    let (code, error) =
        daemon.request("PATCH", "/apps/shop", Some(json!({"placementWeight":null})));
    assert_eq!(code, 400, "{error}");
    assert!(error.to_string().contains("placementWeight"), "{error}");
}

#[test]
fn a_proxy_cuts_a_write_before_or_after_the_store_takes_it() {
    const RECORD: &str = "_organism/apps/shop.json";
    let harness = Harness::start();
    for (cut, landed) in [(Cut::BeforeStore, false), (Cut::AfterStore, true)] {
        let bucket = harness.bucket();
        let proxy = harness.proxy();
        let mut daemon = harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                ..DaemonConfig::default()
            },
        );
        proxy.cut_writes(&["/_organism/apps/shop.json"], 2, cut);
        daemon.create_app("shop");
        assert_eq!((proxy.writes(), proxy.cut()), (1, false), "{cut:?}");
        let created = bucket.get(RECORD).unwrap();

        // Never answered: organismd is killed while it writes.
        let mut request = UnixStream::connect(&daemon.socket).unwrap();
        let body = r#"{"memoryMb":256}"#;
        write!(
            request,
            "PATCH /apps/shop HTTP/1.1\r\nHost: organismd\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        wait_until("the write to be cut", Duration::from_secs(30), || {
            proxy.cut().then_some(())
        });
        daemon.kill();
        let stored = bucket.get(RECORD).unwrap();
        assert_eq!(stored != created, landed, "{cut:?}: {stored}");
    }
}

#[test]
fn a_proxy_counts_a_request_line_however_it_arrives() {
    let harness = Harness::start();
    let proxy = harness.proxy();
    let address = proxy.endpoint.strip_prefix("http://").unwrap();
    let mut client = TcpStream::connect(address).unwrap();
    client.set_nodelay(true).unwrap();
    // A line in pieces, and one right after a body without a line end.
    for part in [
        "PU",
        "T /nowhere/sh",
        "op HTTP/1.1\r\nHost: store\r\nContent-Length: 4\r\n\r\nbodyGET /nowhere/shop?n",
        "ext HTTP/1.1\r\nHost: store\r\nConnection: close\r\n\r\n",
    ] {
        client.write_all(part.as_bytes()).unwrap();
        // So the proxy reads each alone.
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut answers = Vec::new();
    let _ = client.read_to_end(&mut answers);
    for line in [
        "PUT /nowhere/shop HTTP/1.1",
        "GET /nowhere/shop?next HTTP/1.1",
    ] {
        assert_eq!(proxy.requests_like(|seen| seen == line), 1, "{line}");
    }
    assert_eq!(proxy.requests(), 2);
}
