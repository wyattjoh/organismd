//! The shape of `GET /apps/{name}/metrics` and what it refuses, against a
//! real daemon.

mod harness;

use std::time::Duration;

use harness::{Daemon, Harness, greeter, now_ms, wait_until};
use serde_json::{Value, json};

#[test]
fn an_app_nothing_was_counted_for_answers_an_empty_range() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));

    for path in [
        "/apps/shop/metrics",
        "/apps/shop/metrics?range=24h",
        "/apps/shop/metrics?worker=shop",
    ] {
        let before = now_ms();
        let (status, body) = daemon.request("GET", path, None);
        assert_eq!(status, 200, "{path}: {body}");
        let end = body["end"].as_u64().expect("an end");
        assert!(before <= end && end <= now_ms(), "{body}");
        assert_eq!(
            body,
            json!({
                "app": "shop",
                "range": "24h",
                "stepSeconds": 60,
                "start": end - 86_400_000,
                "end": end,
                "recording": true,
                "histogram": {"scale": 3, "unit": "us"},
                "dropped": {"batches": 0, "exporter": false},
                "series": [],
                "instances": [],
            }),
            "{path}"
        );
    }

    for (path, expected) in [
        ("/apps/shop/metrics?worker=nothing", 404),
        ("/apps/nothing/metrics", 404),
        ("/apps/shop/metrics?range=7d", 400),
        ("/apps/shop/metrics?range=30d", 400),
        ("/apps/shop/metrics?range=", 400),
        ("/apps/shop/metrics?since=1", 400),
        ("/apps/shop/metrics?range=24h&range=24h", 400),
    ] {
        let (status, body) = daemon.request("GET", path, None);
        assert_eq!(status, expected, "{path}: {body}");
        assert!(body["error"].is_string(), "{path}: {body}");
    }
}

fn metrics(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", "/apps/shop/metrics", None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Requests counted over every series.
fn counted(body: &Value) -> u64 {
    (body["series"].as_array().unwrap().iter())
        .flat_map(|series| series["points"].as_array().unwrap())
        .map(|point| point["count"].as_u64().unwrap())
        .sum()
}

fn wait_counted(daemon: &Daemon, count: u64) {
    wait_until("the request to be counted", Duration::from_secs(30), || {
        (counted(&metrics(daemon)) == count).then_some(())
    });
}

fn view(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Turns recording on or off, which Rolls the App.
fn record_requests(daemon: &Daemon, on: bool) {
    let pid = view(daemon)["instances"][0]["pid"].clone();
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({"recordRequests": on})));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["recordRequests"], on, "{body}");
    assert_ne!(body["instances"][0]["pid"], pid, "{body}");
}

#[test]
fn an_app_can_turn_recording_off_and_on() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    assert_eq!(view(&daemon)["recordRequests"], true);
    assert_eq!(daemon.app_get("shop", "/").0, 200);
    wait_counted(&daemon, 1);

    record_requests(&daemon, false);
    assert_eq!(daemon.app_get("shop", "/").0, 200);
    // Longer than workerd's export delay: nothing more is coming.
    std::thread::sleep(Duration::from_secs(2));
    let body = metrics(&daemon);
    assert_eq!(body["recording"], false, "{body}");
    assert_eq!(counted(&body), 1, "what was counted before: {body}");

    daemon.stop();
    let daemon = harness.daemon(&bucket);
    assert_eq!(view(&daemon)["recordRequests"], false);
    wait_until("the App to answer", Duration::from_secs(30), || {
        (view(&daemon)["instances"][0]["ready"] == true).then_some(())
    });
    assert_eq!(daemon.app_get("shop", "/").0, 200);
    std::thread::sleep(Duration::from_secs(2));
    let body = metrics(&daemon);
    assert_eq!(body["recording"], false, "{body}");
    assert_eq!(counted(&body), 0, "{body}");

    record_requests(&daemon, true);
    assert_eq!(metrics(&daemon)["recording"], true);
    assert_eq!(daemon.app_get("shop", "/").0, 200);
    wait_counted(&daemon, 1);
}

/// The whole way: workerd's export, the Instance's receiver, the counts and
/// the route.
#[test]
fn a_request_to_an_app_is_counted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let version = daemon.commit_artifact("shop", greeter("hello"));
    assert_eq!(daemon.app_get("shop", "/").0, 200);

    let series = wait_until("the request to be counted", Duration::from_secs(30), || {
        let (status, body) = daemon.request("GET", "/apps/shop/metrics", None);
        assert_eq!(status, 200, "{body}");
        let series = body["series"].as_array().unwrap().clone();
        (!series.is_empty()).then_some(series)
    });
    assert_eq!(series.len(), 1, "{series:?}");
    assert_eq!(series[0]["worker"], "shop", "{series:?}");
    assert_eq!(series[0]["version"], version.as_str(), "{series:?}");
    let point = &series[0]["points"][0];
    assert_eq!(point["count"], 1, "{series:?}");
    assert_eq!(point["triggers"], json!({"http": 1}), "{series:?}");
    assert_eq!(point["statuses"], json!({"2xx": 1}), "{series:?}");
}
