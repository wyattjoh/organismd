//! Opt-in, end-to-end State read characterization. See docs/state-read-benchmark.md.
mod harness;

use std::time::{Duration, Instant};

use harness::{DaemonConfig, Harness};
use serde_json::json;

const STACK: &str = "state-read-bench";
const SAMPLES: usize = 5;

#[test]
#[ignore = "run explicitly with devenv SeaweedFS; creates disposable buckets"]
fn state_read_latency() {
    let harness = Harness::start();
    println!(
        "profile_ms,accepted_writes,resources,operation,p50_ms,p50_requests,p50_responses,worst_of_5_ms,worst_of_5_requests,worst_of_5_responses"
    );
    for (writes, resources) in [(16, 4), (48, 12), (128, 24), (128, 48), (192, 96)] {
        let bucket = harness.bucket();
        let proxy = harness.proxy();
        let daemon = harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                ..DaemonConfig::default()
            },
        );
        let stage = format!("/state/stacks/{STACK}/stages/dev");
        let (status, grant) = daemon.request(
            "POST",
            &format!("{stage}/lease"),
            Some(json!({ "holder": "state-read-bench", "ttlSeconds": 3600 })),
        );
        assert_eq!(status, 201, "{grant}");
        let token = grant["token"].as_str().unwrap();
        let mut newest = String::new();
        for i in 0..writes {
            let (path, value) = if i % 16 == 15 {
                (format!("{stage}/output"), json!({ "write": i }))
            } else {
                let index = if i == 0 {
                    0
                } else {
                    1 + (i - 1) % (resources - 1)
                };
                newest = format!("R{index:03}");
                (
                    format!("{stage}/resources/{newest}"),
                    json!({ "status": if index == 0 { "replaced" } else { "created" }, "write": i }),
                )
            };
            let (status, body) = daemon.request_with(
                "PUT",
                &path,
                &[("Organism-Stack-Lease", token)],
                Some(value),
            );
            assert_eq!(status, 200, "State write {i}: {body}");
        }
        // The final write is always an output write: output is at the root,
        // while R000 must follow the entire accepted history.
        let latest_output = json!({ "write": writes - 1 });
        for delay_ms in [0, 10] {
            proxy.response_delay(Duration::from_millis(delay_ms));
            for (operation, path, expected) in [
                ("old_resource", format!("{stage}/resources/R000"), None),
                ("new_resource", format!("{stage}/resources/{newest}"), None),
                (
                    "output",
                    format!("{stage}/output"),
                    Some(latest_output.clone()),
                ),
                ("list", format!("{stage}/resources"), None),
                ("replaced", format!("{stage}/replaced-resources"), None),
            ] {
                // Preserve the count paired with each latency: sorting times
                // separately from request counts misattributes a slow sample.
                let mut samples = Vec::with_capacity(SAMPLES);
                // Warmup is separate; all measured requests still go over the
                // Unix HTTP API and the proxy, not through State internals.
                for sample in 0..=SAMPLES {
                    let before = proxy.requests();
                    let answered = proxy.responses();
                    let started = Instant::now();
                    let (status, body) = daemon.request("GET", &path, None);
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(status, 200, "{operation}: {body}");
                    match operation {
                        "old_resource" => assert_eq!(body["write"], 0),
                        "new_resource" => assert!(body["write"].as_u64().is_some()),
                        "output" => assert_eq!(Some(body), expected),
                        "list" => assert_eq!(body.as_array().unwrap().len(), resources),
                        "replaced" => {
                            assert_eq!(body.as_array().unwrap().len(), 1);
                            assert_eq!(body[0]["write"], 0);
                        }
                        _ => unreachable!(),
                    }
                    if sample > 0 {
                        samples.push((
                            elapsed,
                            proxy.requests() - before,
                            proxy.responses() - answered,
                        ));
                    }
                }
                samples.sort_by(|a, b| a.0.total_cmp(&b.0));
                let median = samples[SAMPLES / 2];
                let worst = samples[SAMPLES - 1];
                println!(
                    "{delay_ms},{writes},{resources},{operation},{:.2},{},{},{:.2},{},{}",
                    median.0, median.1, median.2, worst.0, worst.1, worst.2,
                );
            }
        }
        // A test bucket is removed on drop, after organismd has stopped.
        drop(daemon);
        drop(bucket);
    }
}

#[test]
#[ignore = "run explicitly with devenv SeaweedFS; creates a disposable bucket"]
fn mixed_raw_and_snapshot_listing_latency() {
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
    let stage = format!("/state/stacks/{STACK}/stages/mixed");
    for index in 0..24 {
        bucket.put(
            &format!("_organism/state/{STACK}/mixed/resources/R{index:03}.json"),
            &json!({ "status": if index == 0 { "replaced" } else { "created" } }).to_string(),
        );
    }
    let (status, grant) = daemon.request(
        "POST",
        &format!("{stage}/lease"),
        Some(json!({ "holder": "mixed-read-bench", "ttlSeconds": 3600 })),
    );
    assert_eq!(status, 201, "{grant}");
    let (status, body) = daemon.request_with(
        "PUT",
        &format!("{stage}/resources/New"),
        &[("Organism-Stack-Lease", grant["token"].as_str().unwrap())],
        Some(json!({ "status": "replaced" })),
    );
    assert_eq!(status, 200, "{body}");
    proxy.response_delay(Duration::from_millis(10));
    for (operation, path, expected_count) in [
        ("mixed_list", format!("{stage}/resources"), 25),
        ("mixed_replaced", format!("{stage}/replaced-resources"), 2),
    ] {
        let mut samples = Vec::with_capacity(SAMPLES);
        for sample in 0..=SAMPLES {
            let before = proxy.requests();
            let answered = proxy.responses();
            let started = Instant::now();
            let (status, body) = daemon.request("GET", &path, None);
            assert_eq!(status, 200, "{operation}: {body}");
            assert_eq!(body.as_array().unwrap().len(), expected_count);
            if sample > 0 {
                samples.push((
                    started.elapsed().as_secs_f64() * 1000.0,
                    proxy.requests() - before,
                    proxy.responses() - answered,
                ));
            }
        }
        samples.sort_by(|a, b| a.0.total_cmp(&b.0));
        println!(
            "{operation}: +10ms p50_ms/requests/responses={:?}, worst_of_5_ms/requests/responses={:?}",
            samples[SAMPLES / 2],
            samples[SAMPLES - 1]
        );
    }
    drop(daemon);
    drop(bucket);
}
