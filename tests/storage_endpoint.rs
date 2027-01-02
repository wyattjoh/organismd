//! The loopback endpoint between each Instance and the store: what an idle App
//! costs, and that no Durable Object or alarm is lost when an Instance,
//! organismd or the Bucket lease goes.

mod harness;

use std::time::Duration;

use harness::{
    Daemon, DaemonConfig, Harness, Proxy, TestBucket, counter, layouts::lease_end, now_ms, signal,
    try_http_get, wait_until,
};
use serde_json::{Value, json};

/// workerd lists its cluster and renews its lease this often.
const HEARTBEAT: Duration = Duration::from_secs(3);
/// A dead Instance's lease (20 s) and the margins around it.
const TAKEOVER: Duration = Duration::from_secs(60);

fn is_node_write(line: &str) -> bool {
    line.starts_with("PUT /") && line.contains("/shop/v1/nodes/")
}

fn node_writes(proxy: &Proxy) -> usize {
    proxy.requests_like(is_node_write)
}

fn pid(daemon: &Daemon) -> u32 {
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    app["instances"][0]["pid"].as_u64().unwrap() as u32
}

/// Counts one request, and only one: a request given up may still count.
fn count(daemon: &Daemon) -> u64 {
    let path = "/?name=one";
    wait_until("the counter answers", TAKEOVER, || {
        let address = daemon.app_address("shop");
        match try_http_get(&address, "shop", path, Some(TAKEOVER)) {
            Ok(answer) if answer.status == 200 => answer.body.trim().parse().ok(),
            _ => None,
        }
    })
}

/// How many of an idle App's requests reach the store in six heartbeats: the
/// renewals of its node's lease, and all else.
fn idle_requests(proxy: &Proxy) -> (usize, usize) {
    // The object's own writes settle first.
    std::thread::sleep(2 * HEARTBEAT);
    let asked = || {
        let mut lines = proxy.lines();
        lines.retain(|line| line.contains("shop"));
        let renewals = lines.iter().filter(|line| is_node_write(line)).count();
        (renewals, lines.len() - renewals)
    };
    let before = asked();
    // The proxy saw the App come to be.
    assert!(before.0 > 0 && before.1 > 0, "{before:?}");
    std::thread::sleep(6 * HEARTBEAT);
    let after = asked();
    (after.0 - before.0, after.1 - before.1)
}

#[test]
fn an_idle_app_sends_the_store_a_lease_renewal_now_and_then_at_the_default_ttl() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(30),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    // Only in the last second before organismd renews the Bucket lease, which
    // it does every 10 s.
    let (renewals, others) = idle_requests(&proxy);
    assert!(renewals <= 2, "{renewals}");
    assert_eq!(others, 0);
}

#[test]
fn an_idle_app_asks_nothing_of_the_store_and_keeps_its_objects() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            // Long enough that every renewal is answered by organismd.
            lease_ttl_seconds: Some(40),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    let idle = |when: &str| assert_eq!(idle_requests(&proxy), (0, 0), "{when}");
    idle("idle");
    let first = pid(&daemon);
    let patch = json!({ "memoryMb": 192 });
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(patch));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_ne!(pid(&daemon), first);
    assert_eq!(count(&daemon), 2);
    idle("after a Roll");
    // The store's word on its lease ran out long ago.
    signal(pid(&daemon), libc::SIGKILL);
    assert_eq!(count(&daemon), 3);
}

/// A Worker whose object sets an alarm for the time it is given and keeps when
/// it ran in an R2 object of its own.
fn alarmed() -> Value {
    json!({
        "module": {"name": "worker.js", "content": r#"
export class Clock {
  constructor(state, env) { this.state = state; this.env = env; }
  async fetch(request) {
    await this.state.storage.setAlarm(Number(new URL(request.url).searchParams.get("at")));
    return new Response("set");
  }
  async alarm() { await this.env.SEEN.put("ran", String(Date.now())); }
}
export default {
  fetch(request, env) { return env.CLOCK.get(env.CLOCK.idFromName("one")).fetch(request); },
};
"#},
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": {"bindings": [{"name": "CLOCK", "class_name": "Clock"}]},
            "migrations": [{"tag": "v1", "new_sqlite_classes": ["Clock"]}],
            "r2_buckets": [{"binding": "SEEN", "bucket_name": "seen"}],
        },
    })
}

fn ran(bucket: &TestBucket) -> bool {
    bucket
        .all_keys()
        .iter()
        .any(|key| key.contains("/seen/") && key.ends_with("ran"))
}

#[test]
fn a_killed_instances_alarm_runs_in_the_next_one() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", alarmed());
    let at = now_ms() + 8_000;
    assert_eq!(
        daemon.app_get("shop", &format!("/?at={at}")),
        (200, "set".into())
    );
    signal(pid(&daemon), libc::SIGKILL);
    // Nothing asks for the object again: the alarm alone must start it.
    wait_until("the alarm runs", TAKEOVER, || ran(&bucket).then_some(()));
    assert!(now_ms() >= at);
}

fn short_lease(proxy: Option<&Proxy>) -> DaemonConfig {
    DaemonConfig {
        lease_ttl_seconds: Some(3),
        endpoint: proxy.map(|proxy| proxy.endpoint.clone()),
        ..DaemonConfig::default()
    }
}

/// Starts organismd once the lease another one left has run out.
fn successor(harness: &Harness, bucket: &TestBucket) -> Daemon {
    std::thread::sleep(Duration::from_secs(5));
    harness.daemon_with(bucket, short_lease(None))
}

#[test]
fn an_instance_writes_nothing_once_organismd_is_killed() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(&bucket, short_lease(Some(&proxy)));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    let instance = pid(&daemon);
    // Such a short Bucket lease could pass to another organismd while an
    // Instance still serves, so every renewal goes to the store.
    let before = node_writes(&proxy);
    wait_until("the lease is renewed", 4 * HEARTBEAT, || {
        (node_writes(&proxy) >= before + 2).then_some(())
    });
    daemon.kill();
    let writes = node_writes(&proxy);
    let next = successor(&harness, &bucket);
    assert_eq!(count(&next), 2);
    // Where nothing ends the Instance with organismd, as on macOS, it has lost
    // its way to the store.
    assert_eq!(node_writes(&proxy), writes);
    if harness::process_alive(instance) {
        signal(instance, libc::SIGKILL);
    }
}

#[test]
fn a_frozen_organismd_loses_its_apps_to_the_next_and_writes_nothing_as_it_wakes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(&bucket, short_lease(Some(&proxy)));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    let instance = pid(&daemon);
    signal(daemon.pid(), libc::SIGSTOP);
    let next = successor(&harness, &bucket);
    assert_eq!(count(&next), 2);
    let requests = proxy.requests_like(|line| line.contains("/shop/"));
    signal(daemon.pid(), libc::SIGCONT);
    assert!(!daemon.wait(Duration::from_secs(20)).success());
    assert!(!harness::process_alive(instance));
    assert_eq!(
        proxy.requests_like(|line| line.contains("/shop/")),
        requests
    );
    assert_eq!(count(&next), 3);
}

#[test]
fn a_frozen_organismds_instance_stops_before_another_can_take_the_bucket() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    let instance = pid(&daemon);
    // Renewed here alone for a while, as late in the Bucket lease as it gets.
    std::thread::sleep(3 * HEARTBEAT);
    signal(daemon.pid(), libc::SIGSTOP);
    let end = lease_end(&bucket);
    // organismd, frozen, doesn't reap it.
    wait_until("the Instance stops", Duration::from_secs(30), || {
        (!harness::process_alive(instance)).then_some(())
    });
    assert!(now_ms() < end, "{} ms late", now_ms() - end);
    // Past the margin for another host's clock.
    std::thread::sleep(Duration::from_millis(end - now_ms() + 6_000));
    let next = harness.daemon(&bucket);
    assert_eq!(count(&next), 2);
    signal(daemon.pid(), libc::SIGCONT);
    assert!(!daemon.wait(Duration::from_secs(20)).success());
    assert_eq!(count(&next), 3);
}

#[test]
fn while_the_bucket_lease_cannot_be_renewed_instances_renew_theirs_in_the_store() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(count(&daemon), 1);
    let instance = pid(&daemon);
    std::thread::sleep(2 * HEARTBEAT);
    let before = node_writes(&proxy);
    proxy.hold_matching("_organism/lease.json");
    wait_until(
        "a renewal reaches the store",
        Duration::from_secs(25),
        || (node_writes(&proxy) > before).then_some(()),
    );
    // Then the Bucket lease runs out, and every Instance with it.
    assert!(!daemon.wait(Duration::from_secs(30)).success());
    assert!(!harness::process_alive(instance));
    proxy.release_held();
    std::thread::sleep(Duration::from_secs(11));
    let next = harness.daemon(&bucket);
    assert_eq!(count(&next), 2);
}
