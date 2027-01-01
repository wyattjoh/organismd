//! `organismctl layout back` takes what the pinned workerd release wrote back to
//! layout 1, and the previous release then serves it.

mod harness;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::{
    Cut, DaemonConfig, Harness, TestBucket, Workerd, free_blocks, http_get, now_ms, signal,
    wait_until,
};
use serde_json::{Value, json};

/// It waits up to 40 s for the leases of the Instances that ran before.
const TIMEOUT: Duration = Duration::from_secs(90);
/// Cuts tried at once each way.
const CUT_LANES: u16 = 6;

/// A config whose Bucket lease soon runs out.
fn brief(workerd: Workerd) -> DaemonConfig {
    DaemonConfig {
        workerd,
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    }
}

/// Runs `organismctl layout back` to its end.
fn way_back(harness: &Harness, bucket: &TestBucket, args: &[&str]) -> (i32, String) {
    (harness.way_back(bucket, &brief(Workerd::Pinned), args)).wait(TIMEOUT)
}

/// Takes the App back, and checks what the bucket then holds of it.
fn take_back(harness: &Harness, bucket: &TestBucket, name: &str) -> String {
    let (code, output) = way_back(harness, bucket, &["--app", name]);
    assert_eq!(code, 0, "{output}");
    assert_back(bucket, name);
    output
}

/// The App's record has no layout, as an organismd from before layouts were
/// recorded needs it, and nothing is left that only layout 2 has.
fn assert_back(bucket: &TestBucket, name: &str) {
    let record = record(bucket, name);
    assert!(record.get("layout").is_none(), "{record}");
    let keys = bucket.keys(&format!("{name}/v1"));
    let newer = |key: &&String| key.ends_with("/leader.json") || key.contains("/system/alarms/");
    assert_eq!(keys.iter().find(newer), None);
}

fn edit_record(bucket: &TestBucket, name: &str, edit: impl FnOnce(&mut Value)) {
    let mut record = record(bucket, name);
    edit(&mut record);
    bucket.put(&format!("_organism/apps/{name}.json"), &record.to_string());
}

fn line<'a>(output: &'a str, name: &str) -> &'a str {
    let start = format!("App {name}: ");
    let mut lines = output.lines().filter_map(|line| line.strip_prefix(&start));
    let line = lines
        .next()
        .unwrap_or_else(|| panic!("no {name}: {output}"));
    assert_eq!(lines.next(), None, "{output}");
    line
}

#[test]
fn every_kind_of_storage_survives_the_way_back_with_shared_and_prefix_credentials() {
    let harness = Harness::start();
    let identity = age::x25519::Identity::generate().to_string();
    let prefix = |workerd| DaemonConfig {
        workerd,
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    let shared = |workerd| DaemonConfig {
        workerd,
        ..DaemonConfig::default()
    };
    let survives = |config: &dyn Fn(Workerd) -> DaemonConfig| {
        let bucket = harness.bucket();
        let daemon = harness.daemon_with(&bucket, config(Workerd::Pinned));
        daemon.create_app("shop");
        daemon.commit_artifact("shop", every_kind());
        let address = serving(&daemon, "shop");
        let (before, coming) = leave_every_kind(&bucket, daemon, &address);
        let run = harness.way_back(&bucket, &config(Workerd::Pinned), &["--all"]);
        let (code, output) = run.wait(TIMEOUT);
        assert_eq!(code, 0, "{output}");
        assert!(
            line(&output, "shop").contains("back in layout 1"),
            "{output}"
        );
        assert_back(&bucket, "shop");

        let started = now_ms();
        let daemon = harness.daemon_with(&bucket, config(Workerd::Previous));
        let address = serving(&daemon, "shop");
        find_every_kind(&bucket, &address, started, &before, &coming);
    };
    thread::scope(|scope| {
        scope.spawn(|| survives(&shared));
        scope.spawn(|| survives(&prefix));
    });
}

type Stored = [(String, Vec<u8>)];

/// Takes a copy of `app`, in layout 2, back, cutting organismctl off at its
/// `at`-th write and killing it there, and then runs it again. Returns whether
/// it made that many writes.
fn cut_way_back(harness: &Harness, bucket: &TestBucket, app: &Stored, at: usize, cut: Cut) -> bool {
    for (key, body) in app {
        bucket.put_bytes(key, body);
    }
    let proxy = harness.proxy();
    proxy.cut_writes(&SHOP_WRITES, at, cut);
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..brief(Workerd::Pinned)
    };
    let mut run = harness.way_back(bucket, &config, &["--app", "shop"]);
    let deadline = Instant::now() + TIMEOUT;
    let ended = loop {
        if proxy.cut() {
            break None;
        }
        if let Some(code) = run.ended() {
            break Some(code);
        }
        assert!(Instant::now() < deadline, "{at}, {cut:?}: {}", run.output());
        thread::sleep(Duration::from_millis(20));
    };
    if ended.is_some() {
        assert_eq!(ended, Some(0), "{at}, {cut:?}: {}", run.output());
        return false;
    }
    run.kill();
    assert_marked(bucket, app, &format!("{at}, {cut:?}"));
    wait_lease_out();
    true
}

/// Those of `objects` that are in shop's Prefix.
fn in_prefix<V>(objects: impl IntoIterator<Item = (String, V)>) -> BTreeMap<String, V> {
    (objects.into_iter())
        .filter(|(key, _)| key.starts_with("shop/"))
        .collect()
}

/// A way back that was cut short changed nothing in shop's Prefix, once
/// `app`, unless the record says that one is under way or done.
fn assert_marked(bucket: &TestBucket, app: &Stored, context: &str) {
    if in_prefix(every_object(bucket)) == in_prefix(app.iter().cloned()) {
        return;
    }
    let (_, before) = (app.iter())
        .find(|(key, _)| key == "_organism/apps/shop.json")
        .expect("the App's record");
    let before: Value = serde_json::from_slice(before).unwrap();
    match record(bucket, "shop").get("layout") {
        None => assert_back(bucket, "shop"),
        Some(layout) => {
            let marker = json!({ "number": before["layout"]["number"], "convertingTo": 1 });
            assert_eq!(*layout, marker, "{context}");
        }
    }
}

/// Tries every cut of `cut`, which returns whether there was a write to cut
/// at, [`CUT_LANES`] at once, each lane with an App that `prepare` left. Then takes
/// the App back and lets the pinned release serve it.
fn try_cuts(
    harness: &Harness,
    ports: u16,
    prepare: impl Fn((u16, u16)) -> Vec<(String, Vec<u8>)> + Sync,
    cut: impl Fn(&TestBucket, &Stored, (u16, u16), usize, Cut) -> bool + Sync,
) -> usize {
    let (runs, cuts) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        for lane in 0..CUT_LANES {
            let (runs, cuts, finished) = (&runs, &cuts, &finished);
            let (prepare, cut) = (&prepare, &cut);
            scope.spawn(move || {
                let first = ports + 4 * lane;
                let port_range = (first, first + 3);
                let app = prepare(port_range);
                while !finished.load(Ordering::SeqCst) {
                    let run = runs.fetch_add(1, Ordering::SeqCst);
                    let (at, how) = (run / 2 + 1, [Cut::BeforeStore, Cut::AfterStore][run % 2]);
                    let bucket = harness.bucket();
                    if cut(&bucket, &app, port_range, at, how) {
                        cuts.fetch_add(1, Ordering::SeqCst);
                    } else {
                        finished.store(true, Ordering::SeqCst);
                    }
                    take_back(harness, &bucket, "shop");
                    let config = DaemonConfig {
                        port_range: Some(port_range),
                        ..DaemonConfig::default()
                    };
                    let mut daemon = harness.daemon_with(&bucket, config);
                    let context = format!("write {at}, {how:?}, from {}", app.len());
                    find_small_app(&bucket, &daemon, &context, false);
                    daemon.stop();
                }
            });
        }
    });
    cuts.into_inner()
}

#[test]
fn a_run_cut_at_any_write_either_way_is_taken_back_by_the_next() {
    let harness = Harness::start();
    let ports = free_blocks(3 * CUT_LANES);
    let converting = |bucket: &TestBucket, app: &Stored, port_range, at, cut| {
        let config = DaemonConfig {
            port_range: Some(port_range),
            ..brief(Workerd::Pinned)
        };
        let finished = cut_conversion(&harness, bucket, app, config, at, cut);
        finished.map(|mut daemon| daemon.stop()).is_none()
    };
    let taking_back = |bucket: &TestBucket, app: &Stored, _, at, cut| {
        cut_way_back(&harness, bucket, app, at, cut)
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let prepare = |ports| small_app(&harness, Workerd::Pinned, ports);
            let cuts = try_cuts(&harness, ports, prepare, taking_back);
            // Both ways to cut the marker, two alarm entries, two writes for
            // each of three objects, the index's leader.json and the rest of
            // it, and the finished record.
            assert!(cuts >= 24, "only {cuts} cuts of the way back");
        });
        scope.spawn(|| {
            let prepare = |ports| small_app(&harness, Workerd::Previous, ports);
            let ports = ports + 4 * CUT_LANES;
            let cuts = try_cuts(&harness, ports, prepare, converting);
            assert!(cuts >= 20, "only {cuts} cuts of the conversion");
        });
        scope.spawn(|| {
            let prepare = |ports| {
                let app = small_app(&harness, Workerd::Previous, ports);
                let bucket = harness.bucket();
                assert!(converting(&bucket, &app, ports, 5, Cut::BeforeStore));
                let marker = json!({ "number": 1, "convertingTo": 2 });
                assert_eq!(record(&bucket, "shop")["layout"], marker);
                every_object(&bucket)
            };
            let ports = ports + 8 * CUT_LANES;
            let cuts = try_cuts(&harness, ports, prepare, taking_back);
            assert!(cuts >= 8, "only {cuts} cuts of the undoing");
        });
    });
}

fn one_that_cannot_go_back_holds_up_no_other(harness: &Harness) {
    let bucket = harness.bucket();
    let names = [
        "copied", "dying", "gone", "good", "held", "imported", "newer", "odd",
    ];
    counted(harness, &bucket, Workerd::Pinned, &names);

    let mut daemon = harness.daemon(&bucket);
    let (code, output) = way_back(harness, &bucket, &["--all"]);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("leased by another organismd"), "{output}");
    assert_eq!(record(&bucket, "good")["layout"], json!({ "number": 2 }));
    assert_eq!(daemon.request("DELETE", "/apps/gone", None).0, 204);
    // An Instance that stops in time takes its record with it.
    let (node, mut lease) = wait_until("App held's node record", INSTANCE_TIMEOUT, || {
        (bucket.keys("held/v1/nodes").into_iter())
            .filter(|key| key.ends_with(".json"))
            .find_map(|key| {
                let lease: Value = serde_json::from_str(&bucket.get(&key)?).ok()?;
                Some((key, lease))
            })
    });
    daemon.stop();

    let (code, output) = way_back(harness, &bucket, &["--app", "shop"]);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("there is no App shop"), "{output}");

    lease["expires_ms"] = json!(now_ms() + 600_000);
    bucket.put(&node, &lease.to_string());
    let leader = (bucket.keys("odd/v1/do").into_iter())
        .find(|key| key.ends_with("/leader.json"))
        .expect("an object's leader.json");
    bucket.put(&leader, "not a leader record");
    edit_record(&bucket, "dying", |record| record["deleting"] = json!(true));
    edit_record(&bucket, "newer", |record| {
        record["layout"]["number"] = json!(3)
    });
    edit_record(&bucket, "copied", |record| {
        record["copying"] = json!({
            "id": "0a",
            "class": { "script": "copied", "className": "Counter" },
            "operation": "export",
        });
    });
    bucket.put("_organism/apps/broken.json", "{}");
    edit_record(&bucket, "imported", |record| {
        record["copying"] = json!({
            "id": "0a",
            "class": { "script": "imported", "className": "Counter" },
            "operation": "import",
            "writing": { "plan": "0b", "objects": 3, "done": 1 },
        });
    });
    let kept = ["copied", "dying", "held", "imported", "newer", "odd"];
    let before = kept.map(|name| stored(&bucket, name));

    let (code, output) = way_back(harness, &bucket, &["--all"]);
    assert_eq!(code, 1, "{output}");
    let id = node.rsplit('/').next().unwrap().trim_end_matches(".json");
    for (name, expected) in [
        ("broken", "failed: decode App broken"),
        (
            "copied",
            "failed: a copy of its Counter objects was cut short",
        ),
        ("dying", "skipped, because its delete has not finished"),
        ("gone", "skipped, because it is deleted"),
        ("good", "back in layout 1: 1 objects and 0 alarms in "),
        ("held", id),
        (
            "imported",
            "run the same import again or `organismctl do imported discard`",
        ),
        ("newer", "layout 3"),
        ("odd", "leader.json is no leader record"),
    ] {
        assert!(line(&output, name).contains(expected), "{name}: {output}");
    }
    for (name, before) in kept.iter().zip(&before) {
        assert_untouched(before, &stored(&bucket, name));
    }
    assert_back(&bucket, "good");
    // Of App held, a later run may do more.
    assert!(output.contains("lease is not released"), "{output}");
    let (code, output) = way_back(harness, &bucket, &["--app", "good"]);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("leased by another organismd"), "{output}");
    wait_lease_out();

    let (code, output) = way_back(harness, &bucket, &["--app", "good"]);
    assert_eq!((code, line(&output, "good")), (0, "already in layout 1"));
    let daemon = harness.daemon_with(&bucket, previous());
    let address = serving(&daemon, "good");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
}

#[test]
fn apps_go_back_twice_after_a_crash_and_beside_one_that_cannot() {
    let harness = Harness::start();
    thread::scope(|scope| {
        scope.spawn(|| there_and_back_twice(&harness));
        scope.spawn(|| alarms_set_before_a_crash_go_back(&harness));
        scope.spawn(|| one_that_cannot_go_back_holds_up_no_other(&harness));
    });
}

/// With one data directory, so each release finds what the other left there.
fn there_and_back_twice(harness: &Harness) {
    let bucket = harness.bucket();
    let data = tempfile::tempdir().unwrap();
    let config = |workerd| DaemonConfig {
        data_dir: Some(data.path().join("data")),
        ..brief(workerd)
    };
    let mut texts = Vec::new();
    for step in 0..5 {
        let workerd = [Workerd::Previous, Workerd::Pinned][step % 2];
        let mut daemon = harness.daemon_with(&bucket, config(workerd));
        if step == 0 {
            daemon.create_app("shop");
            daemon.commit_artifact("shop", rooms());
        }
        let address = serving(&daemon, "shop");
        if step > 0 {
            let alarm = format!("alarm/step{}", step - 1);
            wait_seen(&bucket, &alarm, INSTANCE_TIMEOUT);
        }
        let read = ask(&address, "/read?room=quiet");
        let notes: Vec<_> = (read["notes"].as_array().unwrap().iter())
            .map(|note| note["body"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(notes, texts, "step {step}");
        let text = format!("step{step}");
        ask(&address, &format!("/write?room=quiet&text={text}"));
        let due = now_ms() + 5_000;
        ask(&address, &format!("/arm?room={text}&at={due}"));
        texts.push(text);
        daemon.stop();
        if workerd == Workerd::Pinned {
            take_back(harness, &bucket, "shop");
        }
    }
}

fn alarms_set_before_a_crash_go_back(harness: &Harness) {
    const ROOMS: usize = 24;
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, brief(Workerd::Pinned));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", rooms());
    let address = serving(&daemon, "shop");
    let due = now_ms() + 20_000;
    thread::scope(|scope| {
        for room in 0..ROOMS {
            let address = &address;
            scope.spawn(move || {
                for call in 0..10 {
                    let at = due + 1_000 * (10 - call);
                    ask(address, &format!("/arm?room=r{room}&at={at}"));
                }
                if room % 4 == 0 {
                    ask(address, &format!("/disarm?room=r{room}"));
                }
            });
        }
    });
    daemon.kill();
    wait_lease_out();
    delete_cut_log_writes(&bucket);
    assert!(!bucket.keys("shop/v1/system/alarms/log").is_empty());

    let output = take_back(harness, &bucket, "shop");
    let armed = (0..ROOMS).filter(|room| room % 4 != 0);
    // The index may still name an alarm that its object no longer has.
    let count = (line(&output, "shop").split(" objects and ").nth(1))
        .and_then(|rest| rest.split(' ').next()?.parse().ok())
        .expect("how many alarms");
    assert!((armed.clone().count()..=ROOMS).contains(&count), "{output}");
    let _daemon = harness.daemon_with(&bucket, previous());
    for room in armed {
        let at = wait_seen(&bucket, &format!("alarm/r{room}"), TIMEOUT);
        assert!(at >= due, "r{room} {} ms early", due - at);
    }
    for room in (0..ROOMS).step_by(4) {
        assert_eq!(seen(&bucket, &format!("alarm/r{room}")), None);
    }
}

/// Nothing in the Prefix changes unless the bucket is known to hold the marker.
#[test]
fn a_marker_that_is_refused_changes_nothing_and_one_that_lands_unheard_counts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Pinned, &["blog", "shop"]);
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..brief(Workerd::Pinned)
    };
    let args = ["--app", "shop"];

    let before = stored(&bucket, "shop");
    proxy.refuse_matching(Some("\"convertingTo\""));
    let (code, output) = harness.way_back(&bucket, &config, &args).wait(TIMEOUT);
    assert_eq!(code, 1, "{output}");
    assert!(proxy.refused_matches() > 0);
    assert!(
        line(&output, "shop").starts_with("not finished"),
        "{output}"
    );
    assert_untouched(&before, &stored(&bucket, "shop"));
    proxy.refuse_matching(None);
    wait_lease_out();

    // The marker's answer is lost.
    proxy.hold_first_response_matching("\"convertingTo\"");
    let run = harness.way_back(&bucket, &config, &args);
    let answer = |what: &str| {
        wait_until(what, TIMEOUT, || proxy.holding_response().then_some(()));
    };
    answer("the marker's answer");
    assert_eq!(
        record(&bucket, "shop")["layout"],
        json!({ "number": 2, "convertingTo": 1 })
    );
    assert_untouched(&in_prefix(before), &in_prefix(stored(&bucket, "shop")));
    proxy.drop_held_response();
    let (code, output) = run.wait(TIMEOUT);
    assert_eq!(code, 0, "{output}");
    assert_back(&bucket, "shop");

    // And the finished record's, where no layout stands between these two.
    proxy.hold_first_response_matching("\"runtime\": \"workerd\",\n  \"classKeys\"");
    let run = harness.way_back(&bucket, &config, &["--app", "blog"]);
    answer("the finished record's answer");
    assert_back(&bucket, "blog");
    proxy.drop_held_response();
    let (code, output) = run.wait(TIMEOUT);
    assert_eq!(code, 0, "{output}");

    let daemon = harness.daemon_with(&bucket, previous());
    for name in ["blog", "shop"] {
        let address = serving(&daemon, name);
        assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    }
}

#[test]
fn a_run_told_to_stop_or_without_its_lease_leaves_the_rest_to_the_next() {
    const OTHER: &str = r#"{"holder":"another","expiresAt":0}"#;
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(
        &harness,
        &bucket,
        Workerd::Pinned,
        &["blog", "news", "shop"],
    );
    let marker = json!({ "number": 2, "convertingTo": 1 });
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..brief(Workerd::Pinned)
    };
    // Holds the answer to the first write below `name`.
    let held = |name: &str, args: &[&str]| {
        proxy.cut_writes(&[&format!("/{name}/v1/")], 0, Cut::BeforeStore);
        proxy.hold_first_response_matching(&format!("PUT /{}/{name}/v1/", bucket.name));
        let run = harness.way_back(&bucket, &config, args);
        wait_until("a write's answer", TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        assert_eq!(record(&bucket, name)["layout"], marker);
        run
    };

    let run = held("blog", &["--all"]);
    signal(run.pid(), libc::SIGTERM);
    thread::sleep(Duration::from_millis(500));
    proxy.forward_held_response();
    let (code, output) = run.wait(Duration::from_secs(4));
    assert_eq!(code, 1, "{output}");
    assert!(
        line(&output, "blog").starts_with("not finished"),
        "{output}"
    );
    for name in ["news", "shop"] {
        assert!(line(&output, name).starts_with("not begun"), "{output}");
    }
    assert_eq!(proxy.writes(), 1, "{output}");
    assert_eq!(record(&bucket, "blog")["layout"], marker);
    assert!(lease_end(&bucket) > now_ms(), "{output}");
    wait_lease_out();
    take_back(&harness, &bucket, "blog");

    // A refusal after the first write: others beside it may be unanswered.
    let run = held("news", &["--app", "news"]);
    let own = own_json(&bucket, "news");
    let whole = bucket.get(&own).unwrap();
    bucket.put(&own, "changed");
    proxy.forward_held_response();
    let (code, output) = run.wait(TIMEOUT);
    assert_eq!(code, 1, "{output}");
    assert!(line(&output, "news").contains("changed during"), "{output}");
    assert!(output.contains("lease is not released"), "{output}");
    assert_eq!(record(&bucket, "news")["layout"], marker);
    wait_lease_out();
    bucket.put(&own, &whole);
    take_back(&harness, &bucket, "news");

    // Another process takes the lease while a write is under way.
    let run = held("shop", &["--app", "shop"]);
    bucket.put(LEASE, OTHER);
    let (code, output) = run.wait(LEASE_TTL * 2);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("lost the Bucket lease"), "{output}");
    assert_eq!(proxy.writes(), 1, "{output}");
    assert_eq!(bucket.get(LEASE).as_deref(), Some(OTHER));
    assert_eq!(record(&bucket, "shop")["layout"], marker);
    proxy.drop_held_response();
    take_back(&harness, &bucket, "shop");

    let daemon = harness.daemon_with(&bucket, previous());
    for name in ["blog", "news", "shop"] {
        let address = serving(&daemon, name);
        assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    }
}
