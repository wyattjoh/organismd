//! D1 migrations an Artifact carries, applied when an App is Committed
//! (ADR 0020): once per database across the App's Workers, refused when
//! two Workers disagree, rolled back on failure, and reported on a first
//! Commit, which has nothing to roll back to.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, http_get, try_http_get, wait_until};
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

/// The JSON `path` on the App's Node answers.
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

    // The member and the anchor both bind `shop-db` with the same
    // migrations; the anchor also binds `logs-db`, whose migrations live in
    // their own directory and table.
    let shared = [CREATE_ITEMS];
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
            &[CREATE_ITEMS, logs_file],
        )
    };
    let anchor = daemon.stage(shop("v1"));
    committed(&daemon, &[(&store, "store"), (&anchor, "shop")]);
    // Applied once for both Workers: celld would skip a second run, so
    // only organismd's log tells one run from two.
    assert_eq!(applied_lines(&daemon, "0001_items.sql", "shop-db"), 1);
    assert_eq!(applied_lines(&daemon, "0001_lines.sql", "logs-db"), 1);

    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
    assert_eq!(json_at(&daemon, "/applied"), json!(["0001_items.sql"]));
    assert_eq!(json_at(&daemon, "/rows?db=LOGS&table=lines"), json!([7]));
    assert_eq!(
        json_at(&daemon, "/applied?db=LOGS&table=schema_log"),
        json!(["0001_lines.sql"])
    );

    // A repeat Commit with the same migrations applies nothing: a second
    // run of the INSERT would add a row, and of the CREATE fail.
    let anchor = daemon.stage(shop("v2"));
    committed(&daemon, &[(&store, "store"), (&anchor, "shop")]);
    assert_eq!(daemon.app_get("shop", "/"), (200, "v2".to_string()));
    assert_eq!(json_at(&daemon, "/rows?table=items"), json!([1]));
    assert_eq!(json_at(&daemon, "/applied"), json!(["0001_items.sql"]));
    assert_eq!(json_at(&daemon, "/rows?db=LOGS&table=lines"), json!([7]));
    assert!(app(&daemon).get("migrationError").is_none());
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
    for anchor in [&other_content, &other_table] {
        let (status, body) = commit(&daemon, &[(&store, "store"), (anchor, "shop")]);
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
    let bad = ("migrations/0003_bad.sql", "INSERT INTO nowhere VALUES (3);");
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
    // one stays applied. A failed Commit restarts the Node asynchronously.
    let address = daemon.app_address("shop");
    let greeting = wait_until(
        "the rolled-back Node to serve again",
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
        "the restored Node to serve again",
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
            .contains("rolling it back before its Node starts"),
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

    // A later Commit whose migrations fail too rolls back onto the first,
    // which keeps its error: no Commit succeeded.
    let worse = (
        "migrations/0003_worse.sql",
        "INSERT INTO nowhere VALUES (4);",
    );
    let worse = daemon.stage(d1_worker(
        "v2",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, bad, worse],
    ));
    let (status, body) = commit(&daemon, &[(&worse, "shop")]);
    assert_eq!(status, 500, "{body}");
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
    let view = app(&daemon);
    assert_eq!(view["workers"][0]["artifact"], failing.as_str(), "{view}");
    let kept = view["migrationError"].as_str().expect("the error is kept");
    assert!(kept.contains("0002_bad.sql"), "{kept}");

    // A later Commit that succeeds clears it.
    let fixed = ("migrations/0002_bad.sql", "INSERT INTO items VALUES (2);");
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

#[test]
fn a_rollback_after_a_failed_migration_survives_a_restart() {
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

    // The last good Commit's Artifact can't be read, so the rollback a
    // failed migration starts fails, and is retried.
    let key = format!("_organism/artifacts/{good}.json");
    let staged = bucket.get(&key).unwrap();
    bucket.put(&key, "not an Artifact");
    let bad = ("migrations/0002_bad.sql", "INSERT INTO nowhere VALUES (2);");
    let failing = daemon.stage(d1_worker(
        "v2",
        &[("DB", "shop-db", None)],
        &[CREATE_ITEMS, bad],
    ));
    let (status, body) = commit(&daemon, &[(&failing, "shop")]);
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("rolling back"),
        "{body}"
    );
    assert!(app(&daemon)["rollbackError"].is_string());
    daemon.stop();

    // A restarted daemon still rolls back rather than adopt the failed
    // Commit, and gets there once the Artifact reads again.
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    assert_ne!(app(&daemon)["workers"][0]["artifact"], failing.as_str());
    bucket.put(&key, &staged);
    wait_until("the rollback to v1", Duration::from_secs(90), || {
        let view = app(&daemon);
        (view["rollbackError"].is_null() && !view["nodes"].as_array()?.is_empty()).then_some(())
    });
    assert_eq!(daemon.app_get("shop", "/"), (200, "v1".to_string()));
    assert_eq!(app(&daemon)["workers"][0]["artifact"], good.as_str());
}
