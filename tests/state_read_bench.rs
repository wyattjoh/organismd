//! Opt-in, end-to-end State read characterization. See docs/state-read-benchmark.md.
mod harness;

use std::time::{Duration, Instant};

use harness::{DaemonConfig, Harness};
use serde_json::json;

const STACK: &str = "state-read-bench";
const SAMPLES: usize = 5;

#[test]
#[ignore = "run explicitly with devenv MinIO; creates disposable buckets"]
fn state_read_latency() {
    let harness = Harness::start();
    println!(
        "profile_ms,commits,resources,operation,p50_ms,p95_ms,bucket_requests_min,bucket_requests_max,bucket_responses_min,bucket_responses_max"
    );
    for (commits, resources) in [(16, 4), (48, 12), (128, 24)] {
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
        for i in 0..commits {
            let (path, value) = if i % 16 == 15 {
                (format!("{stage}/output"), json!({ "commit": i }))
            } else {
                let index = if i == 0 {
                    0
                } else {
                    1 + (i - 1) % (resources - 1)
                };
                newest = format!("R{index:03}");
                (
                    format!("{stage}/resources/{newest}"),
                    json!({ "status": if index == 0 { "replaced" } else { "created" }, "commit": i }),
                )
            };
            let (status, body) = daemon.request_with(
                "PUT",
                &path,
                &[("Organism-Stack-Lease", token)],
                Some(value),
            );
            assert_eq!(status, 200, "commit {i}: {body}");
        }
        // The final commit is always an output write: output is at the root,
        // while R000 must follow the entire accepted history.
        let latest_output = json!({ "commit": commits - 1 });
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
                let mut times = Vec::with_capacity(SAMPLES);
                let mut counts = Vec::with_capacity(SAMPLES);
                let mut responses = Vec::with_capacity(SAMPLES);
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
                        "old_resource" => assert_eq!(body["commit"], 0),
                        "new_resource" => assert!(body["commit"].as_u64().is_some()),
                        "output" => assert_eq!(Some(body), expected),
                        "list" => assert_eq!(body.as_array().unwrap().len(), resources),
                        "replaced" => {
                            assert_eq!(body.as_array().unwrap().len(), 1);
                            assert_eq!(body[0]["commit"], 0);
                        }
                        _ => unreachable!(),
                    }
                    if sample > 0 {
                        times.push(elapsed);
                        counts.push(proxy.requests() - before);
                        responses.push(proxy.responses() - answered);
                    }
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "{delay_ms},{commits},{resources},{operation},{:.2},{:.2},{},{},{},{}",
                    times[SAMPLES / 2],
                    times[SAMPLES - 1],
                    counts.iter().min().unwrap(),
                    counts.iter().max().unwrap(),
                    responses.iter().min().unwrap(),
                    responses.iter().max().unwrap(),
                );
            }
        }
        // A test bucket is removed on drop, after organismd has stopped.
        drop(daemon);
        drop(bucket);
    }
}
