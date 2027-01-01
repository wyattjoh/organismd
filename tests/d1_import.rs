//! `organismctl d1 <app> import`: a Cloudflare D1 export loaded into an App's
//! database, seen through the App's Worker and the command's output.

mod harness;

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Output, Stdio};

use harness::{Daemon, DaemonConfig, Harness, Workerd, http_get};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "a-test-token-that-is-long-enough";

/// The schema the App's migrations make: an older form of what [`EXPORT`]
/// holds, and an index on the tracking table itself.
const MIGRATION: &str = "
CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT);
CREATE TABLE posts (id INTEGER PRIMARY KEY, author INTEGER REFERENCES users(id));
CREATE INDEX posts_old ON posts(author);
CREATE VIEW authors AS SELECT email FROM users;
CREATE TRIGGER greeted AFTER INSERT ON users BEGIN UPDATE users SET email = 'old'; END;
CREATE INDEX applied_by_name ON d1_migrations(name);
";

/// As `wrangler d1 export` writes it: a child table before its parent, rows
/// beside their tables, and indexes, triggers and views last.
const EXPORT: &str = r#"PRAGMA defer_foreign_keys=TRUE;
CREATE TABLE d1_migrations(
		id         INTEGER PRIMARY KEY AUTOINCREMENT,
		name       TEXT UNIQUE,
		applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL
);
INSERT INTO "d1_migrations" ("id","name","applied_at") VALUES(1,'0001_cloudflare.sql','2026-01-01 00:00:00');
CREATE TABLE posts (id INTEGER PRIMARY KEY, author INTEGER NOT NULL REFERENCES users(id), body TEXT);
INSERT INTO "posts" ("id","author","body") VALUES(10,2,replace('a\nb','\n',char(10)));
INSERT INTO "posts" ("id","author","body") VALUES(11,1,'it''s');
CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT UNIQUE);
INSERT INTO "users" ("id","email") VALUES(1,'ada');
INSERT INTO "users" ("id","email") VALUES(2,'bob');
CREATE TABLE categories (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES categories(id), name TEXT);
INSERT INTO "categories" ("id","parent","name") VALUES(1,3,'leaf');
INSERT INTO "categories" ("id","parent","name") VALUES(2,2,'its own');
INSERT INTO "categories" ("id","parent","name") VALUES(3,NULL,'root');
DELETE FROM sqlite_sequence;
INSERT INTO "sqlite_sequence" ("name","seq") VALUES('d1_migrations',1);
INSERT INTO "sqlite_sequence" ("name","seq") VALUES('users',7);
CREATE INDEX posts_author ON posts(author);
CREATE TRIGGER touched AFTER INSERT ON posts BEGIN UPDATE users SET email = email || '!' WHERE id = new.author; END;
CREATE VIEW authors AS SELECT email FROM users ORDER BY id;
"#;

/// A Worker that answers `/?db=<binding>&sql=` with the rows as arrays, or 400
/// with D1's error. Its databases share one migration, if it isn't empty.
fn sql_worker(databases: &[&str], migration: &str) -> Value {
    let d1: Vec<Value> = (databases.iter())
        .map(|name| json!({ "binding": name, "database_name": name }))
        .collect();
    let migrations = match migration {
        "" => json!([]),
        sql => json!([{ "name": "migrations/0001_init.sql", "content": sql }]),
    };
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const db = env[url.searchParams.get("db")];
    try {
      return Response.json(await db.prepare(url.searchParams.get("sql")).raw());
    } catch (error) {
      return new Response(error.message, { status: 400 });
    }
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01", "d1_databases": d1 },
        "d1Migrations": migrations,
    })
}

fn ask(daemon: &Daemon, db: &str, sql: &str) -> (u16, String) {
    let sql = utf8_percent_encode(sql, NON_ALPHANUMERIC);
    http_get(&daemon.app_address("shop"), &format!("/?db={db}&sql={sql}"))
}

/// What the App's Worker reads.
fn read(daemon: &Daemon, db: &str, sql: &str) -> Value {
    let (status, body) = ask(daemon, db, sql);
    assert_eq!(status, 200, "{sql}: {body}\n{}", daemon.logs());
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("{sql}: {body}"))
}

/// Everything in the database's schema, and the migrations it has applied.
fn state(daemon: &Daemon, db: &str) -> Value {
    let schema = "SELECT type, name, sql FROM sqlite_schema ORDER BY type, name";
    let applied = "SELECT id, name, applied_at FROM d1_migrations ORDER BY id";
    json!([read(daemon, db, schema), read(daemon, db, applied)])
}

/// Runs `organismctl d1 shop import` over the socket, or the TCP API if
/// `remote`, and checks that it leaves none of its temporary files.
fn import(daemon: &Daemon, remote: bool, db: &str, dump: &str) -> Output {
    let (files, temporary) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let path = files.path().join("dump.sql");
    std::fs::write(&path, dump).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_organismctl"));
    command
        .args(["d1", "shop", "import", db])
        .arg(&path)
        .env("TMPDIR", temporary.path())
        .env_remove("ORGANISM_URL")
        .env_remove("ORGANISM_SOCKET");
    if remote {
        let address = daemon.remote.expect("the daemon serves no TCP API");
        command
            .env("ORGANISM_URL", format!("http://{address}"))
            .env("ORGANISM_API_TOKEN", TOKEN);
    } else {
        command.env("ORGANISM_SOCKET", &daemon.socket);
    }
    let output = command.output().expect("run organismctl");
    let left = std::fs::read_dir(temporary.path()).unwrap().count();
    assert_eq!(left, 0, "temporary files are left");
    output
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn imported(daemon: &Daemon, remote: bool, db: &str, dump: &str) -> Output {
    let output = import(daemon, remote, db, dump);
    let error = stderr(&output);
    assert!(output.status.success(), "{error}\n{}", daemon.logs());
    output
}

/// The error of an import that fails.
fn refused(daemon: &Daemon, db: &str, dump: &str) -> String {
    let output = import(daemon, false, db, dump);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(output.stdout.is_empty(), "{output:?}");
    error
}

#[test]
fn an_export_takes_the_place_of_the_schema_that_migrations_made() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = || DaemonConfig {
        api_token: Some(TOKEN.into()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["local", "remote"], MIGRATION));

    for (db, remote) in [("local", false), ("remote", true)] {
        let history = "SELECT id, name, applied_at FROM d1_migrations";
        let applied = read(&daemon, db, history);
        let output = imported(&daemon, remote, db, EXPORT);
        let progress = stderr(&output);
        assert!(progress.contains("7 of 7 rows"), "{progress}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout, format!("imported 7 rows into 3 tables of {db}\n"));

        assert_eq!(
            read(&daemon, db, "SELECT * FROM posts ORDER BY id"),
            json!([[10, 2, "a\nb"], [11, 1, "it's"]])
        );
        assert_eq!(
            read(&daemon, db, "SELECT * FROM categories ORDER BY id"),
            json!([[1, 3, "leaf"], [2, 2, "its own"], [3, null, "root"]])
        );
        assert_eq!(
            read(&daemon, db, "SELECT * FROM authors"),
            json!([["ada"], ["bob"]])
        );
        // Nothing of the old schema or the import itself is left, and the
        // App's own migration history is as it was.
        let names = "SELECT name FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY name";
        assert_eq!(
            read(&daemon, db, names),
            json!([
                ["applied_by_name"],
                ["authors"],
                ["categories"],
                ["d1_migrations"],
                ["posts"],
                ["posts_author"],
                ["touched"],
                ["users"]
            ])
        );
        assert_eq!(read(&daemon, db, history), applied);
        assert_eq!(applied[0][1], "0001_init.sql");

        for (sql, why) in [
            ("INSERT INTO posts VALUES (12, 99, '')", "FOREIGN KEY"),
            ("INSERT INTO categories VALUES (4, 99, '')", "FOREIGN KEY"),
            ("INSERT INTO users (email) VALUES ('ada')", "UNIQUE"),
        ] {
            let (status, body) = ask(&daemon, db, sql);
            assert!(status == 400 && body.contains(why), "{sql}: {body}");
        }
        // The counter goes on from the source's, and the trigger fires.
        read(&daemon, db, "INSERT INTO users (email) VALUES ('eve')");
        read(&daemon, db, "INSERT INTO posts VALUES (12, 8, 'new')");
        assert_eq!(
            read(&daemon, db, "SELECT * FROM users ORDER BY id"),
            json!([[1, "ada"], [2, "bob"], [8, "eve!"]])
        );
    }

    let before = state(&daemon, "local");
    let error = refused(&daemon, "local", EXPORT);
    for table in ["users", "posts", "categories"] {
        assert!(error.contains(&format!("{table:?}")), "{error}");
    }
    assert!(!error.contains("d1_migrations"), "{error}");
    assert_eq!(state(&daemon, "local"), before);

    assert!(daemon.stop().success());
    let daemon = harness.daemon_with(&bucket, config());
    daemon.wait_restored();
    for db in ["local", "remote"] {
        assert_eq!(
            read(&daemon, db, "SELECT id, body FROM posts ORDER BY id"),
            json!([[10, "a\nb"], [11, "it's"], [12, "new"]])
        );
    }
}

#[test]
fn values_of_every_size_and_class_arrive_as_they_were() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    // The database has an id beside its name, and a tracking table of its own.
    let mut worker = sql_worker(&["db"], "CREATE TABLE gone (a);");
    let database = &mut worker["config"]["d1_databases"][0];
    database["database_id"] = "the-id".into();
    database["migrations_table"] = "applied".into();
    // Another Worker binds it too, without migrations or the table's name.
    let mut member = sql_worker(&["db"], "");
    member["config"]["d1_databases"][0]["database_id"] = "the-id".into();
    let workers = [("member", member), ("shop", worker)].map(|(script, artifact)| {
        let artifact = daemon.stage(artifact);
        json!({ "artifact": artifact, "script": script, "service": null, "public": null })
    });
    let commit = json!({ "workers": workers, "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let history = read(&daemon, "db", "SELECT * FROM applied");

    // The exporter writes a blob as hex. Hex of the largest here is more than
    // D1 takes as one value.
    let blob = |bytes: usize| format!("X'{}'", "00FF7A".repeat(bytes / 3));
    let values = [
        "1".into(),
        "1.0".into(),
        "'1'".into(),
        "9007199254740993".into(),
        "0.1".into(),
        "NULL".into(),
        format!("'{}'", "é'' ".repeat(60_000)),
        blob(300_000),
        blob(6_000_000),
    ];
    let mut dump = String::from("CREATE TABLE v (id INTEGER PRIMARY KEY, v);\n");
    for (id, value) in values.iter().enumerate() {
        writeln!(dump, "INSERT INTO v VALUES ({id}, {value});").unwrap();
    }
    let output = imported(&daemon, false, "the-id", &dump);
    // A table that the dump doesn't hold goes, and the command says so.
    assert!(stderr(&output).contains("\"gone\""), "{}", stderr(&output));
    assert_eq!(read(&daemon, "db", "SELECT * FROM applied"), history);

    let classes = "SELECT typeof(v), CASE WHEN id < 6 THEN CAST(v AS TEXT) END FROM v ORDER BY id";
    assert_eq!(
        read(&daemon, "db", classes),
        json!([
            ["integer", "1"],
            ["real", "1.0"],
            ["text", "1"],
            ["integer", "9007199254740993"],
            ["real", "0.1"],
            ["null", null],
            ["text", null],
            ["blob", null],
            ["blob", null]
        ])
    );
    let text = "SELECT length(v), replace(v, 'é'' ', '') FROM v WHERE id = 6";
    assert_eq!(read(&daemon, "db", text), json!([[180_000, ""]]));
    let blobs = "SELECT length(v), hex(substr(v, 1, 3)), hex(substr(v, -3)) FROM v WHERE id > 6 ORDER BY id";
    assert_eq!(
        read(&daemon, "db", blobs),
        json!([
            [300_000, "00FF7A", "00FF7A"],
            [6_000_000, "00FF7A", "00FF7A"]
        ])
    );
}

#[test]
fn a_refused_or_failed_import_changes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], MIGRATION));
    let before = state(&daemon, "db");

    let loops = "CREATE TABLE teams (id INTEGER PRIMARY KEY, lead INTEGER REFERENCES people(id));
        CREATE TABLE people (id INTEGER PRIMARY KEY, team INTEGER REFERENCES teams(id));
        INSERT INTO teams VALUES (1, 1);
        INSERT INTO people VALUES (1, 1);";
    let error = refused(&daemon, "db", loops);
    let named = error.contains("\"teams\"") && error.contains("\"people\"");
    assert!(named && error.contains("loop"), "{error}");
    let error = refused(&daemon, "db", "ATTACH 'other.sqlite' AS other;");
    assert!(error.contains("ATTACH"), "{error}");
    let error = refused(&daemon, "db", "CREATE VIRTUAL TABLE t USING fts5(a);");
    assert!(error.contains("virtual table"), "{error}");
    let error = refused(&daemon, "nope", EXPORT);
    assert!(error.contains("\"nope\""), "{error}");
    assert_eq!(state(&daemon, "db"), before);

    // The App's own index holds this name, which only the swap finds out.
    let clash = format!("{EXPORT}CREATE INDEX applied_by_name ON users(email);\n");
    let error = refused(&daemon, "db", &clash);
    assert!(error.contains("applied_by_name already exists"), "{error}");
    assert!(error.contains("left the live data unchanged"), "{error}");
    assert_eq!(state(&daemon, "db"), before);

    // What an import that was killed leaves behind is no obstacle.
    for sql in [
        "CREATE TABLE _organism_import (run TEXT)",
        "CREATE TABLE _organism_import_0_0 (id INTEGER PRIMARY KEY)",
        "CREATE TABLE _organism_import_0_1 (up REFERENCES _organism_import_0_0)",
        "INSERT INTO _organism_import_0_0 VALUES (1)",
        "INSERT INTO _organism_import_0_1 VALUES (1)",
    ] {
        read(&daemon, "db", sql);
    }
    imported(&daemon, false, "db", EXPORT);
    let left = "SELECT name FROM sqlite_schema WHERE name LIKE '_organism_import%'";
    assert_eq!(read(&daemon, "db", left), json!([]));
}

#[test]
fn a_roll_during_the_load_is_waited_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.into()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let migration = "CREATE TABLE pages (body TEXT);";
    daemon.commit_artifact("shop", sql_worker(&["db"], migration));

    const ROWS: usize = 6_000;
    let mut dump = String::from("CREATE TABLE pages (id INTEGER PRIMARY KEY, body TEXT);\n");
    for id in 0..ROWS {
        writeln!(
            dump,
            "INSERT INTO pages VALUES ({id}, '{}');",
            "x".repeat(10_000)
        )
        .unwrap();
    }
    let files = TempDir::new().unwrap();
    let path = files.path().join("dump.sql");
    std::fs::write(&path, dump).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_organismctl"))
        .args(["d1", "shop", "import", "db"])
        .arg(&path)
        .env("ORGANISM_URL", format!("http://{}", daemon.remote.unwrap()))
        .env("ORGANISM_API_TOKEN", TOKEN)
        .env_remove("ORGANISM_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run organismctl");
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut progress = String::new();
    for line in lines.by_ref().map(Result::unwrap) {
        progress.push_str(&line);
        progress.push('\n');
        if line.contains("loading") {
            let limit = json!({ "memoryMb": 700 });
            let (status, body) = daemon.request("PATCH", "/apps/shop", Some(limit));
            assert_eq!(status, 200, "{body}");
        }
    }
    assert!(child.wait().unwrap().success(), "{progress}");
    assert!(progress.contains("waiting"), "{progress}");
    let pages = "SELECT count(*), sum(length(body)) FROM pages";
    assert_eq!(read(&daemon, "db", pages), json!([[ROWS, ROWS * 10_000]]));
}

#[test]
fn a_batch_too_large_for_d1_is_sent_again_in_halves() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // The release whose D1 fails on large transactions.
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            workerd: Workerd::Previous,
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    // No migrations: the database holds no table at all.
    daemon.commit_artifact("shop", sql_worker(&["db"], ""));

    const ROWS: usize = 20_000;
    let mut dump = String::from("CREATE TABLE codes (id INTEGER PRIMARY KEY, code TEXT UNIQUE);\n");
    // xorshift: unique text in no order, which touches pages all over the index.
    let mut bits = 0x9e37_79b9_7f4a_7c15_u64;
    let mut sum = 0;
    for id in 0..ROWS {
        bits ^= bits << 13;
        bits ^= bits >> 7;
        bits ^= bits << 17;
        let number = bits % 1000;
        sum += number;
        let text = format!("{bits:016x}").repeat(4);
        writeln!(
            dump,
            "INSERT INTO codes VALUES ({id}, '{number:03}{text}');"
        )
        .unwrap();
    }
    let output = imported(&daemon, false, "db", &dump);
    let progress = stderr(&output);
    assert!(progress.contains("trying fewer"), "{progress}");
    let codes = "SELECT count(*), sum(CAST(substr(code, 1, 3) AS INTEGER)) FROM codes";
    assert_eq!(read(&daemon, "db", codes), json!([[ROWS, sum]]));
}
