//! What is kept of an App's metrics in the bucket (ADR 0036), against a real
//! daemon and store: that it survives a restart and a kill, is read back for
//! longer ranges, goes with the App, and never holds anything up.

mod harness;

use std::io::{Read as _, Write as _};
use std::thread;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness, TestBucket, greeter, now_ms, wait_until};
use serde_json::{Value, json};

const PREFIX: &str = "_organism/metrics/shop";
const HOUR_MS: u64 = 60 * 60 * 1000;
const WITHIN: Duration = Duration::from_secs(30);

/// Saves every 200 ms rather than every 5 minutes.
fn saving_often() -> DaemonConfig {
    DaemonConfig {
        env: vec![("ORGANISM_TEST_METRICS_SAVE_MS".into(), "200".into())],
        ..DaemonConfig::default()
    }
}

/// How many requests `GET /apps/shop/metrics` over `range` counts.
fn counted(daemon: &Daemon, range: &str) -> u64 {
    let path = format!("/apps/shop/metrics?range={range}");
    let (status, body) = daemon.request("GET", &path, None);
    assert_eq!(status, 200, "{body}");
    let series = body["series"].as_array().unwrap().iter();
    let points = series.flat_map(|series| series["points"].as_array().unwrap());
    points.map(|point| point["count"].as_u64().unwrap()).sum()
}

fn wait_counted(daemon: &Daemon, expected: u64) {
    wait_until("the requests to be counted", WITHIN, || {
        (counted(daemon, "24h") == expected).then_some(())
    });
}

fn send(daemon: &Daemon, requests: usize) {
    for _ in 0..requests {
        assert_eq!(daemon.app_get("shop", "/").0, 200);
    }
}

fn shop(daemon: &Daemon) {
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
}

fn objects(bucket: &TestBucket) -> Vec<String> {
    bucket.sizes(PREFIX).into_keys().collect()
}

#[test]
fn figures_survive_clean_restarts_and_are_never_doubled() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // At the usual interval, so only the stop's save can have stored them.
    let mut daemon = harness.daemon(&bucket);
    shop(&daemon);
    send(&daemon, 3);
    wait_counted(&daemon, 3);
    assert!(daemon.stop().success());
    assert!(!objects(&bucket).is_empty(), "{}", daemon.logs());
    // Every receiver was let go of.
    let logs = daemon.logs();
    assert!(!logs.contains("before all batches were counted"), "{logs}");

    let mut daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    wait_counted(&daemon, 3);
    send(&daemon, 2);
    wait_counted(&daemon, 5);
    assert_eq!(counted(&daemon, "7d"), 5);
    assert!(daemon.stop().success());

    let daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    wait_counted(&daemon, 5);
    // Loaded once: it doesn't grow as saves go by.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(counted(&daemon, "24h"), 5);
    assert_eq!(counted(&daemon, "30d"), 5);
}

#[test]
fn a_kill_loses_no_more_than_what_was_not_yet_saved() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = || DaemonConfig {
        lease_ttl_seconds: Some(3),
        ..saving_often()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    shop(&daemon);
    send(&daemon, 3);
    wait_counted(&daemon, 3);
    // Several intervals, so all three are stored.
    thread::sleep(Duration::from_secs(2));
    daemon.kill();
    // The killed daemon's lease runs out.
    thread::sleep(Duration::from_secs(5));

    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    wait_counted(&daemon, 3);
}

/// A day object as organismd writes it, holding `count` requests of `shop` in
/// `hour`.
fn day_object(created: u64, hour: u64, count: u64, exporter: bool) -> Vec<u8> {
    let cell = json!([
        0,
        1,
        count,
        0,
        [count, 0, 0, 0, 0],
        [0, count, 0, 0, 0, 0],
        count,
        []
    ]);
    let body = json!({
        "at": hour / 24,
        "scale": 3,
        "created": created,
        "names": ["shop", "sha256:old"],
        "slices": [{
            "offset": hour % 24,
            "dropped": 0,
            "exporter": exporter,
            "cells": [cell],
            "instances": [],
        }],
    });
    let start = b"OMTR\x01".to_vec();
    let mut encoder = flate2::write::ZlibEncoder::new(start, flate2::Compression::default());
    encoder.write_all(body.to_string().as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn created(bucket: &TestBucket) -> u64 {
    let record = bucket.get("_organism/apps/shop.json").expect("a record");
    let record: Value = serde_json::from_str(&record).unwrap();
    record["created"].as_u64().expect("an incarnation")
}

#[test]
fn longer_ranges_read_the_days_of_this_incarnation_and_a_delete_takes_them() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, saving_often());
    shop(&daemon);
    let hour = now_ms() / HOUR_MS - 3 * 24;
    let day = format!("{PREFIX}/day-{:02}", hour / 24 % 31);
    bucket.put_bytes(&day, &day_object(created(&bucket), hour, 4, false));

    let (status, body) = daemon.request("GET", "/apps/shop/metrics?range=7d", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stepSeconds"], 3600, "{body}");
    assert_eq!(body["since"], hour * HOUR_MS, "{body}");
    assert_eq!(body["series"][0]["version"], "sha256:old", "{body}");
    assert_eq!(
        body["series"][0]["points"][0]["t"],
        hour * HOUR_MS,
        "{body}"
    );
    assert_eq!(counted(&daemon, "30d"), 4);
    assert_eq!(counted(&daemon, "24h"), 0);

    send(&daemon, 1);
    wait_counted(&daemon, 1);
    assert_eq!(counted(&daemon, "7d"), 5);
    wait_until("an hourly object", WITHIN, || {
        objects(&bucket)
            .iter()
            .any(|key| key.contains("/hour-"))
            .then_some(())
    });
    let old: Vec<_> = objects(&bucket)
        .into_iter()
        .map(|key| {
            let bytes = bucket.get_bytes(&key).expect("an object");
            (key, bytes)
        })
        .collect();

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert_eq!(objects(&bucket), Vec::<String>::new());
    // Nothing late brings one back.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(objects(&bucket), Vec::<String>::new());

    // A later App of the name ignores the earlier one's objects.
    shop(&daemon);
    for (key, bytes) in &old {
        bucket.put_bytes(key, bytes);
    }
    let mut daemon = daemon;
    assert!(daemon.stop().success());
    let daemon = harness.daemon_with(&bucket, saving_often());
    daemon.wait_restored();
    send(&daemon, 1);
    wait_counted(&daemon, 1);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(counted(&daemon, "24h"), 1);
    assert_eq!(counted(&daemon, "30d"), 1);
}

/// The 7 or 30 day answer of App `shop`.
fn long_range(daemon: &Daemon, range: &str) -> Value {
    let path = format!("/apps/shop/metrics?range={range}");
    let (status, body) = daemon.request("GET", &path, None);
    assert_eq!(status, 200, "{body}");
    body
}

#[test]
fn longer_ranges_take_the_warning_before_them_and_say_what_a_newer_day_leaves_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, saving_often());
    shop(&daemon);
    let day_of = |hour: u64| format!("{PREFIX}/day-{:02}", hour / 24 % 31);

    for (range, days) in [("7d", 7), ("30d", 30)] {
        // Again should the hour turn between the write and the read.
        let mut key = String::new();
        wait_until("the warning of the hour before", WITHIN, || {
            let before = now_ms() / HOUR_MS - days * 24;
            key = day_of(before);
            bucket.put_bytes(&key, &day_object(created(&bucket), before, 4, true));
            let body = long_range(&daemon, range);
            (body["dropped"]["exporter"] == true && body["series"] == json!([])).then_some(())
        });
        bucket.delete(&key);
    }

    let hour = now_ms() / HOUR_MS - 3 * 24;
    let mut newer = day_object(created(&bucket), hour, 4, false);
    newer[4] = 9;
    bucket.put_bytes(&day_of(hour), &newer);
    let body = long_range(&daemon, "7d");
    assert_eq!(body["complete"], false, "{body}");
    assert_eq!(body["leftOut"], true, "{body}");
    let (status, body) = daemon.request("GET", "/apps/shop/metrics", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.get("complete"), None, "{body}");
    assert_eq!(body.get("leftOut"), None, "{body}");
}

#[test]
fn a_store_that_hangs_on_metrics_delays_no_count_deploy_or_stop() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    proxy.hold_matching("_organism/metrics/");
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..saving_often()
        },
    );
    shop(&daemon);
    send(&daemon, 2);
    wait_counted(&daemon, 2);
    wait_until("a save to hang", WITHIN, || proxy.holding().then_some(()));

    let began = Instant::now();
    daemon.commit_artifact("shop", greeter("again"));
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );
    send(&daemon, 1);
    wait_counted(&daemon, 3);

    let began = Instant::now();
    assert!(daemon.stop().success());
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );
    assert!(
        daemon
            .logs()
            .contains("stopping before all metrics were saved"),
        "{}",
        daemon.logs()
    );
    assert_eq!(objects(&bucket), Vec::<String>::new());

    // What is stored can't be loaded meanwhile, which an answer says.
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..saving_often()
        },
    );
    daemon.wait_restored();
    let (status, body) = daemon.request("GET", "/apps/shop/metrics", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["complete"], false, "{body}");
    assert_eq!(body.get("leftOut"), None, "{body}");
    proxy.release_held();
}

#[test]
fn what_looks_secret_in_a_failed_request_is_not_in_the_bucket() {
    const SECRETS: [&str; 7] = [
        "sk_live_51HxQ2eLkdIwHu7",
        "bob.smith@example.com",
        "https://internal.example.com/reset?code=abc",
        "correct horse battery staple",
        "4111111111111111",
        "zzSecretTypeName",
        // The stack: the function that threw.
        "zzStackFrame",
    ];
    /// A bare word, which cleaning is documented to miss.
    const MISSED: &str = "swordfish";

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, saving_often());
    daemon.create_app("shop");
    let mut throwing = greeter("unused");
    throwing["module"]["content"] = json!(
        r#"
        function zzStackFrame(said) { throw new Error(said); }
        export default { async fetch(request) {
            const url = new URL(request.url);
            if (url.pathname === "/dom") throw new DOMException("x", "zzSecretTypeName");
            zzStackFrame(url.searchParams.get("said"));
        } };
    "#
    );
    daemon.commit_artifact("shop", throwing);
    // The token, the email, the URL, the quoted password and the number.
    let said = "token%20sk_live_51HxQ2eLkdIwHu7%20for%20bob.smith@example.com%20\
                at%20https://internal.example.com/reset%3Fcode%3Dabc%20\
                password%20%22correct%20horse%20battery%20staple%22%20\
                card%204111111111111111%20word%20swordfish";
    assert_eq!(daemon.app_get("shop", &format!("/?said={said}")).0, 500);
    assert_eq!(daemon.app_get("shop", "/dom").0, 500);

    let stored = wait_until("the errors to be stored", WITHIN, || {
        let stored: String = objects(&bucket)
            .into_iter()
            .map(|key| {
                let bytes = bucket.get_bytes(&key).expect("an object");
                let mut json = String::new();
                flate2::read::ZlibDecoder::new(&bytes[5..])
                    .read_to_string(&mut json)
                    .expect("a metrics object");
                json
            })
            .collect();
        (stored.contains(MISSED) && stored.contains(r#""other_types":1"#)).then_some(stored)
    });
    let cleaned = "token <id> for <email> at <url> password <text> card <number> word swordfish";
    assert!(stored.contains(cleaned), "{stored}");
    for secret in SECRETS {
        assert!(!stored.contains(secret), "{secret}: {stored}");
    }
    // Nor are they anywhere else organismd writes about the App's metrics.
    let (_, body) = daemon.request("GET", "/apps/shop/metrics?range=7d", None);
    for secret in SECRETS {
        assert!(!body.to_string().contains(secret), "{secret}: {body}");
    }
}
