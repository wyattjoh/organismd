//! The shape of `GET /apps/{name}/metrics` and what it refuses, against a
//! real daemon.

mod harness;

use harness::{Harness, greeter, now_ms};
use serde_json::json;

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
