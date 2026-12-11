//! INFRA-446 staging boundary: an App record exists before any runtime exists.

mod harness;

use harness::{Harness, only_worker};
use serde_json::Value;

#[test]
fn creating_an_app_records_workerd_intent_without_starting_an_instance() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);

    let app = daemon.create_app("idle");
    assert!(app["nodes"].as_array().unwrap().is_empty(), "{app}");
    assert!(app["version"].is_null(), "{app}");
    assert!(app["workers"].as_array().unwrap().is_empty(), "{app}");

    let record: Value = serde_json::from_str(
        &bucket
            .get("_organism/apps/idle.json")
            .expect("Registry record"),
    )
    .expect("valid Registry record");
    assert_eq!(record["runtime"], "workerd", "{record}");
    assert!(record["version"].is_null(), "{record}");
    assert!(record["deployed"].is_null(), "{record}");

    let (status, body) = daemon.request(
        "POST",
        "/apps/idle/commit",
        Some(only_worker("idle", &"a".repeat(64))),
    );
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().is_some_and(
            |message| message.contains("workerd Commit activation is not yet available")
        ),
        "{body}"
    );
    let (status, current) = daemon.request("GET", "/apps/idle", None);
    assert_eq!(status, 200, "{current}");
    assert!(current["nodes"].as_array().unwrap().is_empty(), "{current}");
    assert!(current["version"].is_null(), "{current}");
    let after: Value = serde_json::from_str(
        &bucket
            .get("_organism/apps/idle.json")
            .expect("Registry record after refused Commit"),
    )
    .expect("valid Registry record");
    assert_eq!(
        record, after,
        "the refused Commit changed the durable record"
    );

    assert!(daemon.stop().success(), "{}", daemon.logs());
}
