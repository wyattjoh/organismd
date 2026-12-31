//! D1 migrations an Artifact carries, applied when an App is Committed
//! (ADR 0020): once per database across the App's Workers, refused when
//! two Workers disagree, rolled back on failure, and reported on a first
//! Commit, which has nothing to roll back to.

mod harness;

use std::time::{Duration, Instant};

use harness::{
    Daemon, DaemonConfig, Harness, http_get, process_peak_memory, try_http_get, wait_until,
};
use serde_json::{Value, json};

/// A Worker binding the D1 databases `databases` (`(binding, name,
/// table)`, `table` its `migrations_table` when set) and carrying
/// `files` (`(path, sql)`) as its migrations. It answers `/applied?db=&table=`
/// with the migrations a database recorded, `/rows?db=&table=` with a
/// table's `n` column, and anything else with its `GREETING`.
fn d1_worker(
    greeting: &str,
    databases: &[(&str, &str, Option<&str>)],
    files: &[(&str, &str)],
) -> Value {
    let d1_databases: Vec<Value> = (databases.iter())
        .map(|(binding, name, table)| {
            let mut database = json!({ "binding": binding, "database_name": name });
            if let Some(table) = table {
                database["migrations_table"] = (*table).into();
                database["migrations_dir"] = format!("{name}-migrations").into();
            }
            database
        })
        .collect();
    let migrations: Vec<Value> = (files.iter())
        .map(|(path, sql)| json!({ "name": path, "content": sql }))
        .collect();
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const db = env[url.searchParams.get("db") ?? "DB"];
    const table = url.searchParams.get("table");
    if (url.pathname === "/applied") {
      const { results } = await db.prepare(`SELECT name FROM ${table ?? "d1_migrations"} ORDER BY id`).all();
      return Response.json(results.map((row) => row.name));
    }
    if (url.pathname === "/rows") {
      const { results } = await db.prepare(`SELECT n FROM ${table} ORDER BY n`).all();
      return Response.json(results.map((row) => row.n));
    }
    return new Response(env.GREETING);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "vars": { "GREETING": greeting },
            "d1_databases": d1_databases,
        },
        "d1Migrations": migrations,
    })
}

/// The shop database's first migration, which creates and fills `items`.
const CREATE_ITEMS: (&str, &str) = (
    "migrations/0001_items.sql",
    "CREATE TABLE items (n INTEGER); INSERT INTO items VALUES (1);",
);

fn worker(artifact: &str, script: &str) -> Value {
    json!({ "artifact": artifact, "script": script, "service": null, "public": null })
}

/// Commits `workers` (`(artifact, script)`, the last the default
/// script) to `shop` and returns the status and body.
fn commit(daemon: &Daemon, workers: &[(&str, &str)]) -> (u16, Value) {
    let (_, default) = workers.last().expect("a Commit has a Worker");
    let workers: Vec<Value> = (workers.iter())
        .map(|(artifact, script)| worker(artifact, script))
        .collect();
    let body = json!({ "workers": workers, "defaultScript": default });
    daemon.request("POST", "/apps/shop/commit", Some(body))
}

fn committed(daemon: &Daemon, workers: &[(&str, &str)]) -> Value {
    let (status, body) = commit(daemon, workers);
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
    body
}

/// The JSON `path` on the App's Instance answers.
fn json_at(daemon: &Daemon, path: &str) -> Value {
    let (status, body) = http_get(&daemon.app_address("shop"), path);
    assert_eq!(status, 200, "GET {path}: {body}\n{}", daemon.logs());
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("GET {path}: {body}"))
}

/// How often organismd logged applying `file` to the database `db`.
fn applied_lines(daemon: &Daemon, file: &str, db: &str) -> usize {
    let line = format!("organism: applied D1 migration {file} to database {db}");
    daemon.logs().matches(&line).count()
}

fn app(daemon: &Daemon) -> Value {
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{body}");
    body
}

#[test]
fn migrations_apply_once_per_database_across_an_apps_workers() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    // The member and the primary Worker both bind `shop-db` with the same
    // migrations; the primary Worker also binds `logs-db`, whose migrations live in
    // their own directory and table.
    let comment = ("migrations/10_comment.sql", "-- no schema change\n");
    let shared = [comment, CREATE_ITEMS];
    let store = daemon.stage(d1_worker("store", &[("DB", "shop-db", None)], &shared));
    let logs_file = (
        "logs-db-migrations/0001_lines.sql",
        "CREATE TABLE lines (n INTEGER); INSERT INTO lines VALUES (7);",
    );
    let shop = |greeting| {
        d1_worker(
            greeting,
            &[
                ("DB", "shop-db", None),
                ("LOGS", "logs-db", Some("schema_log")),
            ],
            &[comment, CREATE_ITEMS, logs_file],
        )
    };
    let primary = daemon.stage(shop("v1"));
    committed(&daemon, &[(&store, "store"), (&primary, "shop")]);
    // Applied once for both Workers: the daemon would skip a second run, so
    // only its log tells one run from two.
    assert_eq!(applied_lines(&daemon, "0001_items.sql", "shop-db"), 1);
    assert_eq!(applied_lines(&daemon, "0001_lines.sql", "logs-db"), 1);

    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
    assert_eq!(
        json_at(&daemon, "/applied"),
        json!(["0001_items.sql", "10_comment.sql"])
    );
    assert_eq!(json_at(&daemon, "/rows?db=LOGS&table=lines"), json!([7]));
    let (status, history) = daemon.request("GET", "/apps/shop/d1/logs-db/migrations", None);
    assert_eq!(status, 200, "{history}");
    assert_eq!(history[0]["id"], 1);
    assert_eq!(history[0]["name"], "0001_lines.sql");
    assert!(history[0]["applied_at"].is_string(), "{history}");
    assert_eq!(
        json_at(&daemon, "/applied?db=LOGS&table=schema_log"),
        json!(["0001_lines.sql"])
    );

    // A repeat Commit with the same migrations applies nothing: a second
    // run of the INSERT would add a row, and of the CREATE fail.
    let primary = daemon.stage(shop("v2"));
    committed(&daemon, &[(&store, "store"), (&primary, "shop")]);
    assert_eq!(daemon.app_get("shop", "/"), (200, "v2".to_string()));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
    assert_eq!(
        json_at(&daemon, "/applied"),
        json!(["0001_items.sql", "10_comment.sql"])
    );
    assert_eq!(json_at(&daemon, "/rows?db=LOGS&table=lines"), json!([7]));
    assert!(app(&daemon).get("migrationError").is_none());
}

#[test]
fn databases_sharing_one_migration_do_not_multiply_its_memory() {
    const MIGRATION_BYTES: usize = 16 * 1024 * 1024;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let names: Vec<String> = (0..32).map(|index| format!("db{index}")).collect();
    let databases: Vec<_> = (names.iter())
        .map(|name| (name.as_str(), name.as_str(), None))
        .collect();

    // Every database takes the files of the one directory they share.
    let artifact = daemon.stage(d1_worker("v1", &databases, &[CREATE_ITEMS]));
    committed(&daemon, &[(&artifact, "shop")]);
    for name in [&names[0], &names[31]] {
        let rows = json_at(&daemon, &format!("/rows?db={name}&table=items"));
        assert_eq!(rows, json!([1]), "{name}");
    }

    // The Commit plans every database's migrations, then is refused for its
    // binding to a class no Worker hosts, before any of them runs.
    let large = "-".repeat(MIGRATION_BYTES);
    let mut artifact = d1_worker(
        "v2",
        &databases,
        &[CREATE_ITEMS, ("migrations/0002_large.sql", &large)],
    );
    artifact["config"]["durable_objects"] =
        json!({ "bindings": [{ "name": "GONE", "class_name": "Gone", "script_name": "gone" }] });
    let artifact = daemon.stage(artifact);
    let staged = process_peak_memory(daemon.pid()).unwrap();
    let (status, body) = commit(&daemon, &[(&artifact, "shop")]);
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("Gone"), "{body}");
    let grown = process_peak_memory(daemon.pid()).unwrap() - staged;
    assert!(
        grown < 4 * MIGRATION_BYTES as u64,
        "organismd grew by {grown} bytes"
    );
}

#[test]
fn conflicting_migrations_are_refused_before_any_deploy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let store = daemon.stage(d1_worker(
        "store",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS],
    ));
    let changed = (CREATE_ITEMS.0, "CREATE TABLE items (n TEXT);");
    let other_content = daemon.stage(d1_worker("v1", &[("DB", "shop-db", None)], &[changed]));
    let mut other_table = d1_worker("v1", &[("DB", "shop-db", None)], &[CREATE_ITEMS]);
    other_table["config"]["d1_databases"][0]["migrations_table"] = "other_log".into();
    let other_table = daemon.stage(other_table);
    for primary in [&other_content, &other_table] {
        let (status, body) = commit(&daemon, &[(&store, "store"), (primary, "shop")]);
        assert_eq!(status, 400, "{body}");
        let error = body["error"].as_str().unwrap();
        for named in ["store", "shop", "shop-db"] {
            assert!(error.contains(named), "{named}: {error}");
        }
    }
    // Nothing deployed: no Version, and no Deployment in the App's Prefix.
    assert_eq!(app(&daemon)["version"], Value::Null);
    assert_eq!(bucket.keys("shop/deploy"), Vec::<String>::new());
}

#[test]
fn a_failing_migration_rolls_back_to_the_last_good_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data_dir = tempfile::tempdir().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data_dir.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");

    let good = daemon.stage(d1_worker("v1", &[("DB", "shop-db", None)], &[CREATE_ITEMS]));
    committed(&daemon, &[(&good, "shop")]);

    let more = ("migrations/0002_more.sql", "INSERT INTO items VALUES (2);");
    let bad = (
        "migrations/0003_bad.sql",
        "INSERT INTO items VALUES (999); INSERT INTO nowhere VALUES (3);",
    );
    let failing = daemon.stage(d1_worker(
        "v2",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, more, bad],
    ));
    let (status, body) = commit(&daemon, &[(&failing, "shop")]);
    assert_eq!(status, 500, "{body}");
    let error = body["error"].as_str().unwrap();
    for named in ["shop-db", "0003_bad.sql", "rolled back"] {
        assert!(error.contains(named), "{named}: {error}");
    }

    // The last good Commit serves again; the migration before the failing
    // one stays applied. A failed Commit restarts the Instance asynchronously.
    let address = daemon.app_address("shop");
    let greeting = wait_until(
        "the rolled-back Instance to serve again",
        Duration::from_secs(10),
        || {
            try_http_get(&address, &address, "/", Some(Duration::from_secs(1)))
                .ok()
                .filter(|response| response.status == 200)
                .map(|response| response.body)
        },
    );
    assert_eq!(greeting, "v1");
    let view = app(&daemon);
    assert_eq!(view["workers"][0]["artifact"], good.as_str(), "{view}");
    assert!(view.get("migrationError").is_none(), "{view}");
    assert_eq!(
        json_at(&daemon, "/applied"),
        json!(["0001_items.sql", "0002_more.sql"])
    );
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1, 2]));

    // The finished rollback is recorded as finished: a restart restores
    // the App as it is, without rolling back again.
    let version = view["version"].clone();
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    let address = daemon.app_address("shop");
    let greeting = wait_until(
        "the restored Instance to serve again",
        Duration::from_secs(10),
        || {
            try_http_get(&address, &address, "/", Some(Duration::from_secs(1)))
                .ok()
                .filter(|response| response.status == 200)
                .map(|response| response.body)
        },
    );
    assert_eq!(greeting, "v1");
    assert!(
        !daemon
            .logs()
            .contains("rolling it back before its Instance starts"),
        "{}",
        daemon.logs()
    );
    assert_eq!(app(&daemon)["version"], version);

    // The next Commit resumes from the failed migration.
    let fixed = ("migrations/0003_bad.sql", "INSERT INTO items VALUES (3);");
    let fixed = daemon.stage(d1_worker(
        "v3",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, more, fixed],
    ));
    committed(&daemon, &[(&fixed, "shop")]);
    assert_eq!(daemon.app_get("shop", "/"), (200, "v3".to_string()));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1, 2, 3]));
}

#[test]
fn a_first_commit_migration_failure_keeps_the_version_and_reports_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");

    let bad = ("migrations/0002_bad.sql", "INSERT INTO nowhere VALUES (3);");
    let failing = daemon.stage(d1_worker(
        "v1",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, bad],
    ));
    let (status, body) = commit(&daemon, &[(&failing, "shop")]);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("0002_bad.sql"),
        "{body}"
    );

    // The new Version stays: there is nothing to roll back to.
    let view = app(&daemon);
    assert!(view["version"].is_string(), "{view}");
    assert_eq!(view["workers"][0]["artifact"], failing.as_str(), "{view}");
    let error = view["migrationError"].as_str().expect("a migration error");
    for named in ["shop-db", "0002_bad.sql"] {
        assert!(error.contains(named), "{named}: {error}");
    }
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
    for args in [&["status"][..], &["app", "show", "shop"]] {
        let output = daemon.organismctl(args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("0002_bad.sql"), "{args:?}: {stdout}");
    }

    // A memory-only Roll keeps the acknowledged Config and its D1 failure.
    let (status, rolled) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    assert_eq!(rolled["version"], view["version"]);
    assert_eq!(rolled["migrationError"], view["migrationError"]);
    assert_eq!(json_at(&daemon, "/applied"), json!(["0001_items.sql"]));

    // A later Commit whose migrations fail too rolls back onto the first,
    // which keeps its error: no Commit succeeded.
    let fixed = ("migrations/0002_bad.sql", "INSERT INTO items VALUES (2);");
    let worse = (
        "migrations/0003_worse.sql",
        "INSERT INTO nowhere VALUES (4);",
    );
    let worse = daemon.stage(d1_worker(
        "v2",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, fixed, worse],
    ));
    let (status, body) = commit(&daemon, &[(&worse, "shop")]);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("0003_worse.sql"),
        "{body}"
    );
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
    let view = app(&daemon);
    assert_eq!(view["workers"][0]["artifact"], failing.as_str(), "{view}");
    let kept = view["migrationError"].as_str().expect("the error is kept");
    assert!(kept.contains("0002_bad.sql"), "{kept}");

    // A later Commit that succeeds clears it.
    let fixed = daemon.stage(d1_worker(
        "v2",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, fixed],
    ));
    committed(&daemon, &[(&fixed, "shop")]);
    assert!(app(&daemon).get("migrationError").is_none());
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1, 2]));
    let output = daemon.organismctl(&["app", "show", "shop"]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("MIGRATION ERROR"));
}

/// Runs `sql` on the shop's database through the Operator.
fn query(daemon: &Daemon, sql: &str) {
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/d1/shop-db/query",
        Some(json!({ "sql": sql })),
    );
    assert_eq!(status, 200, "{sql}: {body}\n{}", daemon.logs());
}

#[test]
fn a_deploy_onto_a_hung_app_migrates_and_keeps_acknowledged_writes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let databases = [("DB", "shop-db", None)];
    let good = daemon.stage(d1_worker("v1", &databases, &[]));
    let next = daemon.stage(d1_worker("v2", &databases, &[CREATE_ITEMS]));
    committed(&daemon, &[(&good, "shop")]);
    query(&daemon, "CREATE TABLE kept (n INTEGER)");
    query(&daemon, "INSERT INTO kept VALUES (7)");

    // A stopped process can't answer SIGTERM, as one in an endless loop
    // can't: the bounded drain kills it, and the migrations wait until the
    // leases it held lapse.
    let pid = app(&daemon)["instances"][0]["pid"].as_u64().unwrap() as u32;
    harness::signal(pid, libc::SIGSTOP);
    committed(&daemon, &[(&next, "shop")]);
    assert!(!harness::process_alive(pid));
    assert_eq!(daemon.app_get("shop", "/"), (200, "v2".to_string()));
    assert_eq!(json_at(&daemon, "/rows?table=kept"), json!([7]));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
}

#[test]
fn a_deploy_just_after_a_hung_instance_restarted_migrates() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            unready_restart_seconds: Some(3),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let databases = [("DB", "shop-db", None)];
    let good = daemon.stage(d1_worker("v1", &databases, &[]));
    let next = daemon.stage(d1_worker("v2", &databases, &[CREATE_ITEMS]));
    committed(&daemon, &[(&good, "shop")]);
    query(&daemon, "CREATE TABLE kept (n INTEGER)");
    query(&daemon, "INSERT INTO kept VALUES (7)");

    let pid = app(&daemon)["instances"][0]["pid"].as_u64().unwrap();
    harness::signal(pid as u32, libc::SIGSTOP);
    wait_until("the replacement", Duration::from_secs(30), || {
        let instance = app(&daemon)["instances"][0].clone();
        (instance["pid"].as_u64() != Some(pid) && instance["ready"] == true).then_some(())
    });
    // The replacement drains cleanly, but the killed Instance still holds
    // the database's lease.
    committed(&daemon, &[(&next, "shop")]);
    assert_eq!(json_at(&daemon, "/rows?table=kept"), json!([7]));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
}

#[test]
fn a_deploy_migrates_a_database_its_old_instance_exited_without_releasing() {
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
    daemon.create_app("shop");
    let databases = [("DB", "shop-db", None)];
    let good = daemon.stage(d1_worker("v1", &databases, &[]));
    let next = daemon.stage(d1_worker("v2", &databases, &[CREATE_ITEMS]));
    committed(&daemon, &[(&good, "shop")]);
    query(&daemon, "CREATE TABLE kept (n INTEGER)");
    query(&daemon, "INSERT INTO kept VALUES (7)");

    // The old Instance can neither release its database nor leave the
    // cluster, as when storage is too slow for its drain. It still exits
    // cleanly, and its lease holds.
    proxy.refuse_matching_either(r#""node":"""#, r#""expires_ms":0"#);
    committed(&daemon, &[(&next, "shop")]);
    assert!(proxy.refused_matches() > 1, "nothing was refused");
    let logs = daemon.logs();
    assert!(!logs.contains("died without handing off"), "{logs}");
    assert!(logs.contains("is not reachable yet"), "{logs}");
    assert_eq!(applied_lines(&daemon, "0001_items.sql", "shop-db"), 1);
    assert_eq!(json_at(&daemon, "/rows?table=kept"), json!([7]));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
    proxy.refuse_matching(None);
}

/// Commits a migration that outlasts its time limit and its Instance's
/// drain, on top of `before`, then one that must succeed right after.
fn migrates_after_a_killed_candidate(before: Option<Value>) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            // Shorter than the leases, so retrying alone can't outlast them.
            migration_timeout_seconds: Some(3),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    if let Some(before) = before {
        let before = daemon.stage(before);
        committed(&daemon, &[(&before, "shop")]);
    }
    let databases = [("DB", "shop-db", None)];
    let endless = (
        "migrations/0002_endless.sql",
        "CREATE TABLE counted (n INTEGER); INSERT INTO counted WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) SELECT count(*) FROM c;",
    );
    let endless = daemon.stage(d1_worker("v2", &databases, &[CREATE_ITEMS, endless]));
    let fixed = (
        "migrations/0002_endless.sql",
        "INSERT INTO items VALUES (2);",
    );
    let fixed = daemon.stage(d1_worker("v3", &databases, &[CREATE_ITEMS, fixed]));

    let (status, body) = commit(&daemon, &[(&endless, "shop")]);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("timed out"),
        "{body}"
    );
    committed(&daemon, &[(&fixed, "shop")]);
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1, 2]));
}

#[test]
fn a_deploy_just_after_a_killed_candidate_migrates() {
    migrates_after_a_killed_candidate(Some(d1_worker("v1", &[("DB", "shop-db", None)], &[])));
}

#[test]
fn a_deploy_just_after_a_killed_first_candidate_migrates() {
    migrates_after_a_killed_candidate(None);
}

#[test]
fn a_long_migration_is_not_taken_for_a_hung_instance() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            unready_restart_seconds: Some(1),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let databases = [("DB", "shop-db", None)];
    let good = daemon.stage(d1_worker("v1", &databases, &[]));
    committed(&daemon, &[(&good, "shop")]);

    // Holds the candidate's only thread for several seconds.
    let long = (
        "migrations/0001_long.sql",
        "CREATE TABLE counted (n INTEGER); INSERT INTO counted WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 40000000) SELECT count(*) FROM c;",
    );
    let next = daemon.stage(d1_worker("v2", &databases, &[long]));
    let started = Instant::now();
    committed(&daemon, &[(&next, "shop")]);
    assert!(
        started.elapsed() > Duration::from_secs(3),
        "too quick to tell"
    );
    assert_eq!(json_at(&daemon, "/rows?table=counted"), json!([40000000]));
    let logs = daemon.logs();
    assert!(!logs.contains("failed its readiness probe"), "{logs}");
    assert_eq!(app(&daemon)["instances"][0]["restarts"], 0);
}

#[test]
fn a_timed_out_ad_hoc_query_reaps_its_instance_before_returning() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            roll_timeout_seconds: Some(5),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let artifact = daemon.stage(d1_worker("v1", &[("DB", "shop-db", None)], &[]));
    committed(&daemon, &[(&artifact, "shop")]);

    let pid = app(&daemon)["instances"][0]["pid"].as_u64().unwrap() as u32;
    harness::signal(pid, libc::SIGSTOP);
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/d1/shop-db/query",
        Some(json!({"sql":"SELECT 1"})),
    );
    assert_eq!(status, 503, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("timed out"),
        "{body}"
    );
    assert!(
        !harness::process_alive(pid),
        "the old Instance may still execute SQL"
    );
    wait_until(
        "the acknowledged Instance to restart",
        Duration::from_secs(15),
        || {
            let (status, _) = daemon.request("GET", "/apps/shop/d1/shop-db/migrations", None);
            (status == 200).then_some(())
        },
    );
}

#[test]
fn the_first_migration_error_survives_an_empty_disk_restore() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let bad = ("migrations/0002_bad.sql", "INSERT INTO nowhere VALUES (2);");
    let failing = daemon.stage(d1_worker(
        "v1",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, bad],
    ));
    let (status, body) = commit(&daemon, &[(&failing, "shop")]);
    assert_eq!(status, 500, "{body}");
    let before = app(&daemon);
    assert!(
        before["migrationError"]
            .as_str()
            .unwrap()
            .contains("0002_bad.sql")
    );
    assert_eq!(before["workers"][0]["artifact"], failing.as_str());
    daemon.stop();

    // Restore the acknowledged Config and error; do not rerun migrations.
    let restored = harness.daemon(&bucket);
    restored.wait_restored();
    assert_eq!(app(&restored)["migrationError"], before["migrationError"]);
    assert_eq!(restored.app_get("shop", "/"), (200, "v1".to_string()));
    assert_eq!(json_at(&restored, "/applied"), json!(["0001_items.sql"]));
    assert!(
        !restored.logs().contains("applied D1 migration"),
        "{}",
        restored.logs()
    );
}

/// A query answering `rows` rows of one MiB of a control character, which
/// JSON writes in six bytes: a reply of `6 * rows` MiB from a result well
/// within what workerd's D1 service returns.
fn escaped_rows(rows: u32) -> Value {
    json!({ "sql": format!(
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {rows}) \
         SELECT replace(hex(zeroblob(524288)), '0', char(1)) AS text FROM c"
    ) })
}

#[test]
fn an_oversized_d1_reply_is_refused_and_the_app_keeps_serving() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let artifact = daemon.stage(d1_worker("v1", &[("DB", "shop-db", None)], &[]));
    committed(&daemon, &[(&artifact, "shop")]);
    let pid = app(&daemon)["instances"][0]["pid"].clone();
    let query = |body| daemon.request("POST", "/apps/shop/d1/shop-db/query", Some(body));

    // Under the 32 MiB limit, the whole reply comes back.
    let (status, body) = query(escaped_rows(5));
    assert_eq!(status, 200, "{}", daemon.logs());
    let rows = body[0]["results"].as_array().expect("results");
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4]["text"], "\u{1}".repeat(1024 * 1024));

    // So does one of many small rows.
    let (status, body) = query(json!({ "sql":
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 200000) \
         SELECT n AS b, 0 AS a FROM c"
    }));
    assert_eq!(status, 200, "{}", daemon.logs());
    let rows = body[0]["results"].as_array().expect("results");
    assert_eq!(rows.len(), 200_000);
    assert_eq!(rows[199_999], json!({ "b": 200_000, "a": 0 }));

    let (status, body) = query(escaped_rows(6));
    assert_eq!(status, 400, "{}", daemon.logs());
    let error = body["error"].as_str().expect("an error");
    assert!(
        error.contains("shop-db") && error.contains("32 MiB"),
        "{error}"
    );

    // The same Instance goes on serving the App and its database.
    assert_eq!(app(&daemon)["instances"][0]["pid"], pid);
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
    let (status, body) = query(json!({ "sql": "SELECT 1 AS n" }));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body[0]["results"], json!([{ "n": 1 }]));
}
