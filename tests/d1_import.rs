//! `organismctl d1 <app> import`: a Cloudflare D1 export loaded into an App's
//! database, seen through the App's Worker and the command's output.

mod harness;

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use harness::{
    Daemon, DaemonConfig, Harness, TestBucket, Workerd, free_blocks, http_get, process_state,
    signal,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "a-test-token-that-is-long-enough";
const ASSUME: &[&str] = &["--assume-migrated"];
/// Every flag that lets an import go on.
const ALL: &[&str] = &[
    "--replace",
    "--drop-missing",
    "--assume-migrated",
    "--force",
];

/// How many tests are here, each with one daemon at a time.
const TESTS: u16 = 27;

/// Serves the TCP API too, and gives each test a Port block of its own, so that
/// none takes the ports that another's App needs to Roll.
fn config() -> DaemonConfig {
    static FIRST: LazyLock<u16> = LazyLock::new(|| free_blocks(TESTS));
    static TAKEN: AtomicU16 = AtomicU16::new(0);
    let block = TAKEN.fetch_add(1, Ordering::Relaxed);
    assert!(block < TESTS, "count this test in TESTS");
    let port = *FIRST + 4 * block;
    DaemonConfig {
        api_token: Some(TOKEN.into()),
        port_range: Some((port, port + 3)),
        ..DaemonConfig::default()
    }
}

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
INSERT INTO "d1_migrations" ("id","name","applied_at") VALUES(1,'0001_init.sql','2026-01-01 00:00:00');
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

/// Migration files that fail when they are applied twice.
const FILES: [(&str, &str); 3] = [
    (
        "0001_users.sql",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);",
    ),
    (
        "0002_posts.sql",
        "CREATE TABLE posts (id INTEGER PRIMARY KEY);",
    ),
    (
        "0003_tags.sql",
        "CREATE TABLE tags (id INTEGER PRIMARY KEY);",
    ),
];

/// What the first two of [`FILES`] and the source's App made.
const DATA: &str = "
CREATE TABLE users (id INTEGER PRIMARY KEY);
INSERT INTO users VALUES (1);
CREATE TABLE posts (id INTEGER PRIMARY KEY);
";

fn with_files(mut worker: Value, files: &[(&str, &str)]) -> Value {
    worker["d1Migrations"] = (files.iter())
        .map(|(name, sql)| json!({ "name": format!("migrations/{name}"), "content": sql }))
        .collect();
    worker
}

/// The history that Alchemy keeps in a D1 database on Cloudflare.
fn alchemy(names: &[&str]) -> String {
    let mut dump = String::from(
        "CREATE TABLE \"__alchemy_migrations\" (
  id INTEGER PRIMARY KEY,
  hash text NOT NULL,
  created_at numeric,
  name text,
  applied_at TEXT
);\n",
    );
    for name in names {
        writeln!(dump, "INSERT INTO __alchemy_migrations (hash, name, applied_at) VALUES ('ab12', '{name}', '2026-01-01 00:00:00');").unwrap();
    }
    dump
}

/// The history that Wrangler keeps.
fn wrangler(table: &str, names: &[&str]) -> String {
    let mut dump = format!(
        "CREATE TABLE {table}(
		id         INTEGER PRIMARY KEY AUTOINCREMENT,
		name       TEXT UNIQUE,
		applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL
);\n"
    );
    for name in names {
        writeln!(dump, "INSERT INTO {table} (name) VALUES ('{name}');").unwrap();
    }
    dump
}

/// The migrations that a table records, in order.
fn names(daemon: &Daemon, db: &str, table: &str) -> Vec<String> {
    let rows = read(daemon, db, &format!("SELECT name FROM {table} ORDER BY id"));
    let rows: Vec<(String,)> = serde_json::from_value(rows).unwrap();
    rows.into_iter().map(|(name,)| name).collect()
}

/// Commits each Worker under its script, with `shop` the default one.
fn commit_workers(daemon: &Daemon, workers: [(&str, Value); 2]) {
    let workers = workers.map(|(script, artifact)| {
        let artifact = daemon.stage(artifact);
        json!({ "artifact": artifact, "script": script, "service": null, "public": null })
    });
    let commit = json!({ "workers": workers, "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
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

/// The report of an import's dry run, and whether it says that it would go on.
fn check(daemon: &Daemon, db: &str, dump: &str, flags: &[&str]) -> (bool, String) {
    let output = import(daemon, false, db, dump, &[flags, &["--check"]].concat());
    let report = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(report.contains("whatever the App writes"), "{report}");
    let last = report.lines().last().unwrap_or_default();
    let goes = last.contains("would go ahead");
    assert_eq!(!goes, last.contains("would be refused"), "{report}");
    let code = if goes { 0 } else { 1 };
    assert_eq!(output.status.code(), Some(code), "{report}");
    (goes, report)
}

/// The schema, the migrations, and the rows and counters of `tables`.
fn everything(daemon: &Daemon, db: &str, tables: &[&str]) -> Value {
    let rows = |table: &&str| read(daemon, db, &format!("SELECT * FROM {table} ORDER BY rowid"));
    let rows: Vec<_> = (tables.iter().chain(&["sqlite_sequence"]))
        .map(rows)
        .collect();
    json!([state(daemon, db), rows])
}

/// Runs `organismctl d1 shop import` over the socket, or the TCP API if
/// `remote`, and checks that it leaves none of its temporary files.
fn import(daemon: &Daemon, remote: bool, db: &str, dump: &str, flags: &[&str]) -> Output {
    let (files, temporary) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let path = files.path().join("dump.sql");
    std::fs::write(&path, dump).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_organismctl"));
    command
        .args(["d1", "shop", "import", db])
        .arg(&path)
        .args(flags)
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

fn imported(daemon: &Daemon, remote: bool, db: &str, dump: &str, flags: &[&str]) -> Output {
    let output = import(daemon, remote, db, dump, flags);
    let error = stderr(&output);
    assert!(output.status.success(), "{error}\n{}", daemon.logs());
    output
}

/// The error of an import that fails.
fn refused(daemon: &Daemon, db: &str, dump: &str) -> String {
    refused_with(daemon, db, dump, &[])
}

fn refused_with(daemon: &Daemon, db: &str, dump: &str, flags: &[&str]) -> String {
    let output = import(daemon, false, db, dump, flags);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(output.stdout.is_empty(), "{output:?}");
    error
}

#[test]
fn an_export_takes_the_place_of_the_schema_that_migrations_made() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = config();
    let port_range = config.port_range;
    let mut daemon = harness.daemon_with(&bucket, config);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["local", "remote"], MIGRATION));

    for (db, remote) in [("local", false), ("remote", true)] {
        let history = "SELECT id, name, applied_at FROM d1_migrations";
        let applied = read(&daemon, db, history);
        let output = imported(&daemon, remote, db, EXPORT, &[]);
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
    for table in [
        "\"users\" (3 rows)",
        "\"posts\" (3 rows)",
        "\"categories\" (3 rows)",
    ] {
        assert!(error.contains(table), "{table}: {error}");
    }
    assert!(error.contains("--replace"), "{error}");
    assert!(!error.contains("d1_migrations"), "{error}");
    assert_eq!(state(&daemon, "local"), before);

    assert!(daemon.stop().success());
    let config = DaemonConfig {
        port_range,
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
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
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    // The database has an id beside its name, and a tracking table of its own.
    let mut worker = sql_worker(&["db"], "CREATE TABLE gone (a);");
    let database = &mut worker["config"]["d1_databases"][0];
    database["database_id"] = "the-id".into();
    database["migrations_table"] = "applied".into();
    // Another Worker binds it too, without migrations or the table's name.
    let mut member = sql_worker(&["db"], "");
    member["config"]["d1_databases"][0]["database_id"] = "the-id".into();
    commit_workers(&daemon, [("member", member), ("shop", worker)]);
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
    let output = imported(
        &daemon,
        false,
        "the-id",
        &dump,
        &["--assume-migrated", "--drop-missing"],
    );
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
    let daemon = harness.daemon_with(&bucket, config());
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

    // The App's own index holds this name.
    let clash = format!("{EXPORT}CREATE INDEX applied_by_name ON users(email);\n");
    let error = refused(&daemon, "db", &clash);
    assert!(error.contains("\"applied_by_name\""), "{error}");
    assert!(!error.contains("loading"), "{error}");
    let (goes, report) = check(&daemon, "db", &clash, ALL);
    assert!(!goes && report.contains("\"applied_by_name\""), "{report}");

    let error = refused(&daemon, "db", &format!("{EXPORT}{COMPOUND}"));
    assert!(error.contains("compound SELECT"), "{error}");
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
    imported(&daemon, false, "db", EXPORT, &[]);
    let left = "SELECT name FROM sqlite_schema WHERE name LIKE '_organism_import%'";
    assert_eq!(read(&daemon, "db", left), json!([]));
}

/// Tables whose foreign keys and triggers stand in the way of dropping them.
const RELATED: &str = "
CREATE TABLE teams (id INTEGER PRIMARY KEY AUTOINCREMENT, lead INTEGER REFERENCES people(id) ON DELETE RESTRICT);
CREATE TABLE people (id INTEGER PRIMARY KEY, team INTEGER REFERENCES teams(id) ON DELETE CASCADE, boss INTEGER REFERENCES people(id) ON DELETE RESTRICT);
CREATE TABLE badges (person INTEGER NOT NULL REFERENCES people(id) ON DELETE RESTRICT, name TEXT);
CREATE TABLE notes (team INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE, body TEXT);
CREATE TABLE comments (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES comments(id) ON DELETE CASCADE);
CREATE TABLE odd (id INTEGER PRIMARY KEY, even INTEGER NOT NULL, up INTEGER REFERENCES even(id) ON DELETE CASCADE);
CREATE TABLE even (id INTEGER PRIMARY KEY, up INTEGER REFERENCES odd(id) ON DELETE CASCADE);
CREATE TABLE pages (tenant INTEGER, id INTEGER PRIMARY KEY, parent INTEGER, UNIQUE (tenant, id),
    FOREIGN KEY (tenant, parent) REFERENCES pages(tenant, id) ON DELETE CASCADE ON UPDATE CASCADE);
CREATE TABLE edits (tenant INTEGER NOT NULL, page INTEGER,
    FOREIGN KEY (tenant, page) REFERENCES pages(tenant, id) ON DELETE CASCADE ON UPDATE CASCADE);
CREATE INDEX people_team ON people(team);
CREATE VIEW leads AS SELECT p.id FROM teams AS t JOIN people AS p ON p.id = t.lead;
CREATE VIEW led AS SELECT count(*) AS n FROM leads;
CREATE TRIGGER kept BEFORE DELETE ON people BEGIN SELECT RAISE(ABORT, 'people stay'); END;
";

/// Rows that reference each other in chains longer than D1 lets a delete follow.
const DEEP: &str = "
INSERT INTO comments WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < 40)
    SELECT n, nullif(n - 1, 0) FROM n;
INSERT INTO odd SELECT id, 0, nullif(id - 1, 0) FROM comments WHERE id % 2;
INSERT INTO even SELECT id, id - 1 FROM comments WHERE id % 2 = 0;
INSERT INTO pages SELECT 1, id, parent FROM comments;
INSERT INTO edits SELECT 1, id FROM comments;
";

#[test]
fn rows_are_replaced_only_when_the_operator_says_so() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let index = "CREATE INDEX applied_by_name ON d1_migrations(name);";
    daemon.commit_artifact("shop", sql_worker(&["db"], index));
    let history = wrangler("d1_migrations", &["0001_init.sql"]);
    let first = format!(
        "{history}{RELATED}
        INSERT INTO teams VALUES (1, NULL), (5, 1);
        INSERT INTO people VALUES (1, 1, NULL), (2, 5, 1);
        INSERT INTO badges VALUES (1, 'gold'), (2, 'tin');
        INSERT INTO notes VALUES (1, 'a'), (5, 'b');
        {DEEP}"
    );
    let second = format!(
        "{history}{}
        CREATE TRIGGER noted AFTER INSERT ON notes BEGIN UPDATE teams SET lead = NULL WHERE id = new.team; END;
        INSERT INTO teams VALUES (3, NULL);
        INSERT INTO people VALUES (7, 3, NULL);
        INSERT INTO notes VALUES (3, 'c');
        {DEEP}
        UPDATE teams SET lead = NULL;",
        RELATED.replace("CREATE VIEW led AS SELECT count(*) AS n FROM leads;", "")
    );
    let tables = [
        "teams", "people", "badges", "notes", "comments", "odd", "even", "pages", "edits",
    ];

    imported(&daemon, false, "db", &first, &[]);
    // Rows in a loop, which the App can make.
    read(&daemon, "db", "UPDATE teams SET lead = 1 WHERE id = 1");
    read(&daemon, "db", "INSERT INTO teams VALUES (NULL, 2)");
    let before = everything(&daemon, "db", &tables);
    let error = refused_with(
        &daemon,
        "db",
        &second,
        &["--drop-missing", "--assume-migrated", "--force"],
    );
    for part in [
        "--replace",
        "\"teams\" (3 rows)",
        "\"people\" (2 rows)",
        "\"badges\" (2 rows)",
        "\"notes\" (2 rows)",
    ] {
        assert!(error.contains(part), "{part}: {error}");
    }
    assert_eq!(everything(&daemon, "db", &tables), before);

    let late = format!("{second}{COMPOUND}");
    let error = refused_with(&daemon, "db", &late, &["--replace"]);
    assert!(error.contains("compound SELECT"), "{error}");
    assert!(error.contains("left the live data unchanged"), "{error}");
    assert!(!error.contains("temporary tables"), "{error}");
    assert_eq!(everything(&daemon, "db", &tables), before);
    let (status, body) = ask(&daemon, "db", "DELETE FROM people");
    assert!(status == 400 && body.contains("people stay"), "{body}");

    let output = imported(&daemon, false, "db", &second, &["--replace"]);
    let progress = stderr(&output);
    assert!(progress.contains("\"teams\" (3 rows)"), "{progress}");
    assert!(progress.contains("whatever the App writes"), "{progress}");
    let after = everything(&daemon, "db", &tables);
    assert_eq!(after[1][0], json!([[3, null]]));
    assert_eq!(after[1][1], json!([[7, 3, null]]));
    assert_eq!(after[1][2], json!([]));
    assert_eq!(after[1][3], json!([[3, "c"]]));
    let names = "SELECT name FROM sqlite_schema WHERE type IN ('view', 'trigger') ORDER BY name";
    assert_eq!(
        read(&daemon, "db", names),
        json!([["kept"], ["leads"], ["noted"]])
    );

    // An import that was killed leaves such rows too.
    for sql in [
        "CREATE TABLE _organism_import (run TEXT)",
        "CREATE TABLE _organism_import_0_0 (id INTEGER PRIMARY KEY, up REFERENCES _organism_import_0_0(id) ON DELETE CASCADE)",
        "INSERT INTO _organism_import_0_0 SELECT id, parent FROM comments",
    ] {
        read(&daemon, "db", sql);
    }
    for dump in [&first, &second] {
        imported(&daemon, false, "db", dump, &["--replace"]);
    }
    assert_eq!(everything(&daemon, "db", &tables), after);
    let next = "INSERT INTO teams VALUES (NULL, 7) RETURNING id";
    assert_eq!(read(&daemon, "db", next), json!([[4]]));
}

#[test]
fn a_check_reports_every_finding_and_writes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], MIGRATION));
    for sql in [
        "INSERT INTO users VALUES (1, 'a'), (2, 'b')",
        // Of an import that was killed.
        "CREATE TABLE _organism_import (run TEXT)",
        "CREATE TABLE _organism_import_0_0 AS SELECT 1",
    ] {
        read(&daemon, "db", sql);
    }
    let tables = ["users", "posts", "_organism_import_0_0"];
    let before = everything(&daemon, "db", &tables);

    let dump = "CREATE TABLE users (id INTEGER PRIMARY KEY);
        INSERT INTO users VALUES (1), (2), (3);
        CREATE TABLE fresh (id);";
    let refusals = [
        "--replace",
        "\"users\" (2 rows)",
        "--drop-missing",
        "\"posts\"",
        "--assume-migrated",
        "0001_init.sql",
    ];
    let (goes, report) = check(&daemon, "db", dump, &[]);
    assert!(!goes, "{report}");
    let error = refused(&daemon, "db", dump);
    for part in refusals {
        assert!(report.contains(part), "{part}: {report}");
        assert!(error.contains(part), "{part}: {error}");
    }
    assert!(!report.contains("_organism_import"), "{report}");
    let counted: Vec<Vec<_>> = (report.lines().take(4))
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(counted[0], ["TABLE", "DUMP", "ROWS", "LIVE", "ROWS"]);
    for row in [
        ["\"users\"", "3", "2"],
        ["\"fresh\"", "0", "-"],
        ["\"posts\"", "-", "0"],
    ] {
        assert!(counted.iter().any(|counted| *counted == row), "{report}");
    }

    // Each flag passes its own refusal alone.
    for (flag, others) in [
        ("--replace", ["--drop-missing", "--assume-migrated"]),
        ("--drop-missing", ["--replace", "--assume-migrated"]),
        ("--assume-migrated", ["--replace", "--drop-missing"]),
    ] {
        let (goes, report) = check(&daemon, "db", dump, &others);
        assert!(!goes && report.contains(flag), "{flag}: {report}");
        for other in others {
            assert!(!report.contains(other), "{other}: {report}");
        }
    }
    let (goes, report) = check(&daemon, "db", dump, &ALL[..3]);
    assert!(goes, "{report}");
    for part in [
        "\"users\" (2 rows)",
        "\"posts\"",
        "0001_init.sql",
        // These daemons run without cgroups.
        "no memory Ceiling",
    ] {
        assert!(report.contains(part), "{part}: {report}");
    }

    let long = "x".repeat(100_000);
    let unsupported = format!(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, up REFERENCES a(id));
        INSERT INTO a VALUES (1, 2), (2, 1), (3, 99);
        CREATE VIEW long AS SELECT '{long}';
        CREATE TABLE _organism_import_1 (id);"
    );
    let (_, report) = check(&daemon, "db", &unsupported, ALL);
    let error = refused_with(&daemon, "db", &unsupported, ALL);
    for part in [
        "in a loop",
        "\"a\" does not have",
        "view \"long\"",
        "\"_organism_import_1\"",
    ] {
        assert!(report.contains(part), "{part}: {report}");
        assert!(error.contains(part), "{part}: {error}");
    }
    assert_eq!(everything(&daemon, "db", &tables), before);

    let output = imported(&daemon, false, "db", dump, &ALL[..3]);
    let progress = stderr(&output);
    assert!(progress.contains("no memory Ceiling"), "{progress}");
    assert_eq!(
        read(&daemon, "db", "SELECT id FROM users"),
        json!([[1], [2], [3]])
    );
}

#[test]
fn names_can_neither_mislead_an_import_nor_reach_the_terminal_raw() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", with_files(sql_worker(&["db"], ""), &FILES[..1]));
    let first = FILES[0].0;
    let clean = |output: &Output, parts: &[&str]| {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let text = format!("{stdout}{}", stderr(output));
        assert!(
            !text.contains(|c: char| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(!text.contains('\u{202e}'), "{text:?}");
        for part in parts {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.lines().any(|line| line == "forged"), "{text}");
    };

    let evil = "red\u{1b}[31m\u{202e}\nforged\n";
    let escaped = r"red\u{1b}[31m\u{202e}\nforged\n";
    let history = wrangler("d1_migrations", &[first, evil]);
    let dump = format!("{history}{DATA}");
    for flags in [&["--check"][..], &[]] {
        let output = import(&daemon, false, "db", &dump, flags);
        assert!(output.status.success(), "{output:?}");
        clean(&output, &[escaped]);
    }
    // Now the App's, which the next dump lacks.
    let dump = wrangler("d1_migrations", &[first]) + DATA;
    for flags in [&["--check", "--replace"][..], &["--replace"]] {
        let output = import(&daemon, false, "db", &dump, flags);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        clean(&output, &[escaped]);
    }
    // SQLite's own words, and D1's, which come from the swap.
    let quoted = format!("INSERT INTO \"{evil}\" VALUES (1);");
    clean(&import(&daemon, false, "db", &quoted, &[]), &[escaped]);
    let history = wrangler("d1_migrations", &[first, evil]);
    let late = format!("{history}{DATA}CREATE VIEW \"{evil}\" AS SELECT 1; {COMPOUND}");
    let output = import(&daemon, false, "db", &late, &["--replace"]);
    clean(&output, &["compound SELECT"]);

    let before = everything(&daemon, "db", &["users"]);
    let shadow = format!("{history}{DATA}CREATE VIEW Pragma_table_xinfo AS SELECT 1 AS name;");
    for flags in [&["--check"][..], ALL] {
        let output = import(&daemon, false, "db", &shadow, flags);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        clean(
            &output,
            &["\"Pragma_table_xinfo\"", "SQLite uses for itself"],
        );
    }
    assert_eq!(everything(&daemon, "db", &["users"]), before);

    // The App's own tables may have such names as well.
    let dump = format!("{history}{DATA}");
    for name in ["pragma_table_list", "PRAGMA_foreign_key_list", "json_each"] {
        read(
            &daemon,
            "db",
            &format!("CREATE TABLE {name} (schema, type, name)"),
        );
        for flags in [&[ALL, &["--check"]].concat(), ALL] {
            let output = import(&daemon, false, "db", &dump, flags);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            clean(&output, &[&format!("{name:?}"), "rename"]);
        }
        read(&daemon, "db", &format!("DROP TABLE {name}"));
    }
    assert_eq!(everything(&daemon, "db", &["users"]), before);
}

#[test]
fn migration_histories_do_not_count_as_rows() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let mut worker = with_files(sql_worker(&["db"], ""), &FILES[..1]);
    worker["config"]["d1_databases"][0]["migrations_table"] = "applied".into();
    daemon.commit_artifact("shop", worker);

    let first = &[FILES[0].0];
    let histories =
        alchemy(first) + &wrangler("applied", first) + &wrangler("d1_migrations", first);
    let schema = format!("{histories}CREATE TABLE users (id INTEGER PRIMARY KEY);");
    read(&daemon, "db", "INSERT INTO users VALUES (1)");
    for flags in [&[], ALL] {
        let error = refused_with(&daemon, "db", &schema, flags);
        assert!(error.contains("the dump holds no rows"), "{error}");
        let (goes, report) = check(&daemon, "db", &schema, flags);
        assert!(!goes, "{report}");
        assert!(report.contains("the dump holds no rows"), "{report}");
    }
    assert_eq!(read(&daemon, "db", "SELECT id FROM users"), json!([[1]]));

    // Nor in the database.
    read(&daemon, "db", "DELETE FROM users");
    let dump = format!("{schema}INSERT INTO users VALUES (2);");
    imported(&daemon, false, "db", &dump, &[]);
    read(&daemon, "db", "DELETE FROM users");
    for table in ["__alchemy_migrations", "d1_migrations", "applied"] {
        assert_eq!(names(&daemon, "db", table), first);
    }
    imported(&daemon, false, "db", &dump, &[]);
    assert_eq!(read(&daemon, "db", "SELECT id FROM users"), json!([[2]]));

    // A key without a unique parent, which can't be written to but dropped.
    let odd = "CREATE TABLE odd (id INTEGER, up REFERENCES odd(id) ON DELETE CASCADE)";
    read(&daemon, "db", odd);
    let flags = ["--replace", "--drop-missing"];
    imported(&daemon, false, "db", &dump, &flags);
}

/// How many rows [`import_during`] loads, which takes a while.
const PAGES: usize = 6_000;

/// A view that only D1 refuses, as the import puts it in place.
const COMPOUND: &str = "CREATE VIEW many AS SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3
    UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7;";

/// Runs an import of [`PAGES`] rows over the TCP API, and `act` with each line
/// that it prints and its process. Answers how it ended and all lines. Only one
/// that is killed may leave its temporary files.
fn import_during(daemon: &Daemon, history: &str, act: impl Fn(&str, u32)) -> (ExitStatus, String) {
    let mut dump = format!("{history}CREATE TABLE pages (id INTEGER PRIMARY KEY, body TEXT);\n");
    for id in 0..PAGES {
        writeln!(
            dump,
            "INSERT INTO pages VALUES ({id}, '{}');",
            "x".repeat(10_000)
        )
        .unwrap();
    }
    let (files, temporary) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let path = files.path().join("dump.sql");
    std::fs::write(&path, dump).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_organismctl"))
        .args(["d1", "shop", "import", "db"])
        .arg(&path)
        .args(["--drop-missing", "--replace"])
        .env("TMPDIR", temporary.path())
        .env("ORGANISM_URL", format!("http://{}", daemon.remote.unwrap()))
        .env("ORGANISM_API_TOKEN", TOKEN)
        .env_remove("ORGANISM_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run organismctl");
    let lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut progress = String::new();
    for line in lines.map(Result::unwrap) {
        progress.push_str(&line);
        progress.push('\n');
        act(&line, child.id());
    }
    let status = child.wait().unwrap();
    let left = std::fs::read_dir(temporary.path()).unwrap().count();
    assert!(left == 0 || !status.success() && status.code().is_none());
    (status, progress)
}

/// Waits for `done`, which should be soon.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `act` with the import's process stopped, and then lets it go on.
fn paused(pid: u32, act: impl FnOnce()) {
    signal(pid, libc::SIGSTOP);
    let acted = catch_unwind(AssertUnwindSafe(act));
    signal(pid, libc::SIGCONT);
    acted.unwrap_or_else(|panic| resume_unwind(panic));
}

const TEMPORARY: &str = "SELECT name FROM sqlite_schema WHERE type = 'table' AND name LIKE '_organism_import%' ORDER BY name";

/// Waits until the running import has loaded rows into its temporary table,
/// and answers with the table's name.
fn wait_for_rows(daemon: &Daemon) -> String {
    let table = || {
        read(daemon, "db", TEMPORARY)[1][0]
            .as_str()
            .map(str::to_owned)
    };
    wait_until("no temporary table", || table().is_some());
    let table = table().unwrap();
    let rows = format!("SELECT count(*) FROM {table}");
    wait_until("no rows", || read(daemon, "db", &rows) != json!([[0]]));
    table
}

/// Runs `deploy` once the import has read the App's history, and stops the
/// import until it is done: a large request that organismd refuses while a Roll
/// runs may lose its answer.
fn import_around(daemon: &Daemon, history: &str, deploy: impl Fn()) -> (bool, String) {
    let (status, progress) = import_during(daemon, history, |line, pid| {
        if line.contains("whatever the App writes") {
            paused(pid, &deploy);
        }
    });
    (status.success(), progress)
}

/// A daemon whose App has the schema of [`MIGRATION`] in its database.
fn shop(harness: &Harness, bucket: &TestBucket) -> Daemon {
    let daemon = harness.daemon_with(bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], MIGRATION));
    daemon
}

#[test]
fn an_import_that_was_killed_leaves_the_data_and_is_no_obstacle() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = shop(&harness, &bucket);
    let history = wrangler("d1_migrations", &["0001_init.sql"]);
    read(&daemon, "db", "INSERT INTO users VALUES (5, 'ada')");
    read(&daemon, "db", "INSERT INTO posts VALUES (1, 5)");
    let live = || {
        [
            "SELECT type, name, sql FROM sqlite_schema WHERE name NOT LIKE '_organism_import%' ORDER BY type, name",
            "SELECT * FROM d1_migrations",
            "SELECT * FROM users",
            "SELECT * FROM posts",
        ]
        .map(|sql| read(&daemon, "db", sql))
    };
    let before = live();
    let (status, progress) = import_during(&daemon, &history, |line, pid| {
        if line.contains("loading") {
            wait_for_rows(&daemon);
            signal(pid, libc::SIGKILL);
        }
    });
    assert!(status.code().is_none(), "{progress}");
    let left = read(&daemon, "db", TEMPORARY);
    assert_eq!(left.as_array().unwrap().len(), 2, "{left}");
    assert_eq!(live(), before);

    imported(&daemon, false, "db", EXPORT, &["--replace"]);
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
    let authors = read(&daemon, "db", "SELECT * FROM authors");
    assert_eq!(authors, json!([["ada"], ["bob"]]));
}

#[test]
fn a_stopped_or_failed_load_leaves_nothing_behind() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = shop(&harness, &bucket);
    let history = wrangler("d1_migrations", &["0001_init.sql"]);
    let before = state(&daemon, "db");
    for (stop, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let (status, progress) = import_during(&daemon, &history, |line, pid| {
            if line.contains("loading") {
                wait_for_rows(&daemon);
                signal(pid, stop);
            }
        });
        assert_eq!(status.code(), Some(code), "{progress}");
        assert!(
            progress.contains("left the live data unchanged"),
            "{progress}"
        );
        assert!(!progress.contains("temporary tables"), "{progress}");
        assert_eq!(state(&daemon, "db"), before);
    }

    // The App gets in the way of the load itself.
    let (status, progress) = import_during(&daemon, &history, |line, pid| {
        if line.contains("loading") {
            paused(pid, || {
                let table = read(&daemon, "db", TEMPORARY)[1][0].clone();
                let table = table.as_str().unwrap().to_owned();
                let refuse = format!(
                    "CREATE TRIGGER refuse BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'no more rows'); END"
                );
                read(&daemon, "db", &refuse);
            });
        }
    });
    assert_eq!(status.code(), Some(1), "{progress}");
    assert!(progress.contains("no more rows"), "{progress}");
    assert!(
        progress.contains("left the live data unchanged"),
        "{progress}"
    );
    assert!(!progress.contains("temporary tables"), "{progress}");
    assert_eq!(state(&daemon, "db"), before);
}

#[test]
fn a_second_import_takes_over_and_the_first_fails() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = shop(&harness, &bucket);
    let history = wrangler("d1_migrations", &["0001_init.sql"]);
    let second = format!("{history}CREATE TABLE second (id); INSERT INTO second VALUES (1);");
    let lost = |status: ExitStatus, progress: &str| {
        assert_eq!(status.code(), Some(1), "{progress}");
        for part in [
            "another import has taken over",
            "left the live data unchanged",
        ] {
            assert!(progress.contains(part), "{part}: {progress}");
        }
        assert!(!progress.contains("temporary tables"), "{progress}");
    };

    // The first goes on while the second is still loading.
    let (status, progress) = import_during(&daemon, &history, |line, first| {
        if !line.contains("loading") {
            return;
        }
        signal(first, libc::SIGSTOP);
        let won = catch_unwind(AssertUnwindSafe(|| {
            import_during(&daemon, &second, |line, pid| {
                if line.contains("loading") {
                    paused(pid, || {
                        signal(first, libc::SIGCONT);
                        let ended = || matches!(process_state(first), None | Some('Z'));
                        wait_until("the first import goes on", ended);
                    });
                }
            })
        }));
        signal(first, libc::SIGCONT);
        let (status, progress) = won.unwrap_or_else(|panic| resume_unwind(panic));
        assert!(status.success(), "{progress}");
    });
    lost(status, &progress);
    assert_eq!(read(&daemon, "db", "SELECT * FROM second"), json!([[1]]));
    let pages = "SELECT count(*), sum(length(body)) FROM pages";
    assert_eq!(read(&daemon, "db", pages), json!([[PAGES, PAGES * 10_000]]));
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));

    // The first goes on once the second has ended.
    for table in ["pages", "second"] {
        read(&daemon, "db", &format!("DELETE FROM {table}"));
    }
    let (status, progress) = import_during(&daemon, &history, |line, pid| {
        if line.contains("loading") {
            paused(pid, || {
                imported(&daemon, false, "db", EXPORT, &["--drop-missing"]);
            });
        }
    });
    lost(status, &progress);
    let authors = read(&daemon, "db", "SELECT * FROM authors");
    assert_eq!(authors, json!([["ada"], ["bob"]]));
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
}

/// What becomes of a request that [`import_past`] sees.
enum Then {
    /// organismd answers it.
    Pass,
    /// organismd answers it, but the answer is lost.
    LoseAnswer,
    /// organismd never hears of it.
    LoseRequest,
    /// organismd answers it, but the import hears that D1 failed.
    SayFailed,
}

/// What the claim, the first batch of rows and the swap hold.
const CLAIM: &str = "CREATE TABLE _organism_import (";
const ROWS: &str = "INSERT INTO \\\"_organism_import_";
const SWAP: &str = "RENAME TO";

/// Runs an import over the TCP API, and asks `decide` about each request's body.
fn import_past(
    daemon: &Daemon,
    dump: &str,
    flags: &[&str],
    mut decide: impl FnMut(&str) -> Then,
) -> (Option<i32>, String) {
    let files = TempDir::new().unwrap();
    let path = files.path().join("dump.sql");
    std::fs::write(&path, dump).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut child = Command::new(env!("CARGO_BIN_EXE_organismctl"))
        .args(["d1", "shop", "import", "db"])
        .arg(&path)
        .args(flags)
        .env("TMPDIR", files.path())
        .env("ORGANISM_URL", url)
        .env("ORGANISM_API_TOKEN", TOKEN)
        .env_remove("ORGANISM_SOCKET")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run organismctl");
    while child.try_wait().unwrap().is_none() {
        let Ok((stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        stream.set_nonblocking(false).unwrap();
        let mut stream = BufReader::new(stream);
        let (mut head, mut length) = (String::new(), 0);
        while stream.read_line(&mut head).unwrap() > 2 {
            let line = head.lines().last().unwrap().to_ascii_lowercase();
            if let Some(value) = line.strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();
        let then = decide(&body);
        if matches!(then, Then::LoseRequest) {
            continue;
        }
        let mut words = head.split(' ');
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let (mut status, mut answer) =
            daemon.remote_request(method, path, Some(TOKEN), serde_json::from_str(&body).ok());
        match then {
            Then::LoseAnswer => continue,
            Then::SayFailed => {
                assert_eq!(status, 200, "{answer}");
                status = 400;
                let error = "D1 database \"db\": internal error; reference = abc";
                answer = json!({ "error": error });
            }
            _ => {}
        }
        let answer = answer.to_string();
        write!(
            stream.get_mut(),
            "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    (output.status.code(), format!("{stdout}{}", stderr(&output)))
}

/// A daemon whose App has an empty database without migrations.
fn empty(harness: &Harness, bucket: &TestBucket) -> Daemon {
    let daemon = harness.daemon_with(bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], ""));
    daemon
}

/// A dump of one table with these ids.
fn users(ids: &str) -> String {
    format!("CREATE TABLE users (id INTEGER PRIMARY KEY); INSERT INTO users VALUES {ids};")
}

const AGAIN: &str = "changed since the import began, run it again";

#[test]
fn a_deploy_that_moves_the_history_while_rows_load_is_not_undone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", with_files(sql_worker(&["db"], ""), &FILES[..1]));

    let dump = wrangler("d1_migrations", &[FILES[0].0]) + &users("(1)");
    let (code, printed) = import_past(&daemon, &dump, &[], |body| {
        if body.contains(SWAP) {
            let alter = ("0002_email.sql", "ALTER TABLE users ADD COLUMN email TEXT;");
            let mut worker = with_files(sql_worker(&["db"], ""), &[alter]);
            worker["config"]["d1_databases"][0]["migrations_table"] = "moved".into();
            daemon.commit_artifact("shop", worker);
        }
        Then::Pass
    });
    assert_eq!(code, Some(1), "{printed}");
    for part in [AGAIN, "left the live data unchanged"] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
    assert_eq!(names(&daemon, "db", "moved"), ["0002_email.sql"]);
    assert_eq!(
        read(&daemon, "db", "SELECT id, email FROM users"),
        json!([])
    );
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
}

#[test]
fn what_changes_before_an_import_writes_is_not_replaced_unseen() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = empty(&harness, &bucket);
    let ids = "SELECT id FROM users";
    // Another import ends after this one has read the database.
    let overtaken = |flags: &[&str]| {
        let mut other = Some(users("(2)"));
        import_past(&daemon, &users("(1)"), flags, |body| {
            if let Some(other) = other.take_if(|_| body.contains(CLAIM)) {
                imported(&daemon, false, "db", &other, flags);
            }
            Then::Pass
        })
    };

    // First it makes the table, and then it only fills it.
    for _ in 0..2 {
        let (code, printed) = overtaken(&[]);
        assert_eq!(code, Some(1), "{printed}");
        for part in [AGAIN, "left the live data unchanged"] {
            assert!(printed.contains(part), "{part}: {printed}");
        }
        assert_eq!(read(&daemon, "db", ids), json!([[2]]));
        read(&daemon, "db", "DELETE FROM users");
    }
    let (code, printed) = overtaken(&["--replace"]);
    assert_eq!(code, Some(0), "{printed}");
    assert_eq!(read(&daemon, "db", ids), json!([[1]]));

    // Another import begins then, whose tables the claim doesn't know.
    let staged = "CREATE TABLE _organism_import_9_0 (id)";
    let (code, printed) = import_past(&daemon, &users("(3)"), &["--replace"], |body| {
        if body.contains(CLAIM) {
            read(&daemon, "db", staged);
        }
        Then::Pass
    });
    assert_eq!(code, Some(1), "{printed}");
    assert!(printed.contains(AGAIN), "{printed}");
    assert_eq!(read(&daemon, "db", ids), json!([[1]]));
    imported(&daemon, false, "db", &users("(3)"), &["--replace"]);
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
}

#[test]
fn an_import_is_reported_only_if_its_own_data_is_there() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], MIGRATION));
    let unclear = "not clear whether the import took effect";

    let (code, printed) = import_past(&daemon, EXPORT, &[], |body| match body.contains(SWAP) {
        true => Then::LoseAnswer,
        false => Then::Pass,
    });
    assert_eq!(code, Some(0), "{printed}");
    assert!(printed.contains("imported 7 rows"), "{printed}");

    // The swap never arrives, and another import runs before this one asks.
    let flags = &["--replace", "--drop-missing", "--assume-migrated"];
    let lost = |during: &dyn Fn()| {
        import_past(&daemon, &users("(1)"), flags, |body| {
            match body.contains(SWAP) {
                true => {
                    during();
                    Then::LoseRequest
                }
                false => Then::Pass,
            }
        })
    };
    let before = state(&daemon, "db");
    let (code, printed) = lost(&|| {
        let failing = format!("{}{COMPOUND}", users("(2)"));
        let output = import(&daemon, false, "db", &failing, flags);
        let error = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert!(error.contains("left the live data unchanged"), "{error}");
        assert!(error.contains("\"_organism_import\""), "{error}");
    });
    assert_eq!(code, Some(1), "{printed}");
    assert!(printed.contains(unclear), "{printed}");
    assert!(!printed.contains("imported 1 rows"), "{printed}");
    assert_eq!(
        read(&daemon, "db", TEMPORARY),
        json!([["_organism_import"]])
    );
    read(&daemon, "db", "DROP TABLE _organism_import");
    assert_eq!(state(&daemon, "db"), before);

    for other in [users("(2), (3)"), DATA.to_owned()] {
        let (code, printed) = lost(&|| {
            imported(&daemon, false, "db", &other, flags);
        });
        assert_eq!(code, Some(1), "{printed}");
        assert!(printed.contains(unclear), "{printed}");
        assert!(!printed.contains("imported 1 rows"), "{printed}");
    }

    // The next import clears what the one before had to leave.
    read(&daemon, "db", "CREATE TABLE _organism_import (run TEXT)");
    let failing = format!("{}{COMPOUND}", users("(2)"));
    refused_with(&daemon, "db", &failing, flags);
    assert_eq!(
        read(&daemon, "db", TEMPORARY),
        json!([["_organism_import"]])
    );
    imported(&daemon, false, "db", &users("(4)"), flags);
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
    assert_eq!(read(&daemon, "db", "SELECT id FROM users"), json!([[4]]));
}

#[test]
fn rows_that_d1_applied_and_then_failed_on_are_not_loaded_twice() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = empty(&harness, &bucket);
    let dump = "CREATE TABLE log (line TEXT); INSERT INTO log VALUES ('a'), ('b'), ('c');";
    let mut failed = false;
    let (code, printed) = import_past(&daemon, dump, &[], |body| {
        if failed || !body.contains(ROWS) {
            return Then::Pass;
        }
        failed = true;
        Then::SayFailed
    });
    assert_eq!(code, Some(1), "{printed}");
    for part in ["error: D1 loaded rows that", "left the live data unchanged"] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
    assert_eq!(
        read(&daemon, "db", "SELECT name FROM sqlite_schema"),
        json!([])
    );
    imported(&daemon, false, "db", dump, &[]);
}

#[test]
fn a_deep_tree_is_no_obstacle_to_the_next_import() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = empty(&harness, &bucket);
    // A root that is its own parent, and a chain longer than D1 deletes.
    let tree = |table: &str| {
        format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, up INTEGER NOT NULL REFERENCES {table} ON DELETE CASCADE);
            INSERT INTO {table} WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < 40)
                SELECT n, max(n - 1, 1) FROM n;"
        )
    };
    imported(&daemon, false, "db", &tree("folders"), &[]);
    let left = tree("_organism_import_0_0");
    for sql in left.split_inclusive(';') {
        read(&daemon, "db", sql.trim());
    }
    imported(&daemon, false, "db", &tree("folders"), &["--replace"]);
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
    let rows = "SELECT count(*), sum(up = max(id - 1, 1)) FROM folders";
    assert_eq!(read(&daemon, "db", rows), json!([[40, 40]]));

    // The App may hold what nothing can cut.
    for sql in [
        "CREATE TABLE ring (a INTEGER NOT NULL, b INTEGER NOT NULL, up INTEGER NOT NULL, PRIMARY KEY (a, b),
            FOREIGN KEY (a, up) REFERENCES ring (a, b) ON DELETE CASCADE)",
        "INSERT INTO ring SELECT 1, id, up FROM folders",
    ] {
        read(&daemon, "db", sql);
    }
    let flags = ["--replace", "--drop-missing"];
    let error = refused_with(&daemon, "db", &users("(1)"), &flags);
    for part in ["ON DELETE CASCADE", "left the live data unchanged"] {
        assert!(error.contains(part), "{part}: {error}");
    }
    assert_eq!(read(&daemon, "db", TEMPORARY), json!([]));
    let rows = "SELECT count(*) FROM ring";
    assert_eq!(read(&daemon, "db", rows), json!([[40]]));
}

#[test]
fn a_check_goes_on_past_what_an_import_can_not() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let workers = ["first", "shop"].map(|script| {
        let mut worker = sql_worker(&["db"], "");
        worker["config"]["d1_databases"][0]["migrations_table"] = format!("{script}_log").into();
        (script, worker)
    });
    commit_workers(&daemon, workers);
    read(&daemon, "db", "CREATE TABLE users (id)");
    read(&daemon, "db", "INSERT INTO users VALUES (1)");
    let dump = wrangler("shop_log", &["0001_users.sql"]) + &users("(1), (2)");
    let reported = |parts: &[&str]| {
        let (goes, report) = check(&daemon, "db", &dump, &[]);
        assert!(!goes, "{report}");
        for part in [&["\"users\" (1 row)", "--replace"], parts].concat() {
            assert!(report.contains(part), "{part}: {report}");
        }
        assert!(!report.contains("0001_users.sql"), "{report}");
        // The App's migrations are no data of its, whichever table holds them.
        assert!(!report.contains("--drop-missing"), "{report}");
    };
    reported(&["\"first_log\"", "none of them exist"]);
    for table in ["first_log", "shop_log"] {
        read(&daemon, "db", wrangler(table, &[]).trim());
    }
    reported(&["\"first_log\"", "several of them exist"]);
    read(&daemon, "db", "CREATE VIEW json_each AS SELECT 1");
    reported(&["\"first_log\"", "\"json_each\"", "rename"]);
}

#[test]
fn rows_near_the_limit_of_a_request_go_alone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = empty(&harness, &bucket);
    // workerd counts such a text twice, and the blob three times.
    let column = "c".repeat(1000);
    let dump = format!(
        "CREATE TABLE texts ({column}); CREATE TABLE blobs (body); CREATE TABLE controls (body);
        INSERT INTO texts VALUES ('\u{20ac}{}'); INSERT INTO blobs VALUES (X'{}');
        INSERT INTO controls VALUES ('{}');",
        "x".repeat(4_194_000),
        "FF".repeat(8_388_500),
        // As JSON this takes six times as much.
        "\u{1}".repeat(8_388_500)
    );
    imported(&daemon, false, "db", &dump, &[]);
    let sizes = format!(
        "SELECT length({column}), length(b.body), length(c.body) FROM texts, blobs AS b, controls AS c"
    );
    assert_eq!(
        read(&daemon, "db", &sizes),
        json!([[4_194_001, 8_388_500, 8_388_500]])
    );
}

#[test]
fn a_roll_during_the_load_is_waited_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", with_files(sql_worker(&["db"], ""), &FILES[..1]));

    let history = wrangler("d1_migrations", &["0001_users.sql"]);
    let (status, progress) = import_during(&daemon, &history, |line, _| {
        if line.contains("loading") {
            let limit = json!({ "memoryMb": 700 });
            let (status, body) = daemon.request("PATCH", "/apps/shop", Some(limit));
            assert_eq!(status, 200, "{body}");
        }
    });
    assert!(status.success(), "{progress}");
    assert!(progress.contains("waiting"), "{progress}");
    let pages = "SELECT count(*), sum(length(body)) FROM pages";
    assert_eq!(read(&daemon, "db", pages), json!([[PAGES, PAGES * 10_000]]));
}

#[test]
fn a_deploy_that_migrates_during_an_import_wins() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", sql_worker(&["db"], ""));

    // The first deploy makes the tracking table, and the second adds to it.
    for shipped in [1, 2] {
        let before: Vec<_> = FILES[..shipped - 1].iter().map(|file| file.0).collect();
        let history = wrangler("d1_migrations", &before);
        let (succeeded, progress) = import_around(&daemon, &history, || {
            let worker = with_files(sql_worker(&["db"], ""), &FILES[..shipped]);
            daemon.commit_artifact("shop", worker);
        });
        assert!(!succeeded, "{progress}");
        let why = match shipped {
            1 => AGAIN,
            _ => "a deploy has changed the migration history",
        };
        for part in [why, "left the live data unchanged"] {
            assert!(progress.contains(part), "{part}: {progress}");
        }
        let now: Vec<_> = FILES[..shipped].iter().map(|file| file.0).collect();
        assert_eq!(names(&daemon, "db", "d1_migrations"), now);
        read(&daemon, "db", "SELECT * FROM users");
        let left =
            "SELECT name FROM sqlite_schema WHERE name LIKE '_organism_import%' OR name = 'pages'";
        assert_eq!(read(&daemon, "db", left), json!([]));
    }
}

#[test]
fn a_deploy_that_migrates_under_another_table_during_an_import_wins() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    // Only the table of the Worker with the files exists, until another has some.
    let deploy = |member: &[_], shop: &[_]| {
        let mut other = with_files(sql_worker(&["db"], ""), member);
        other["config"]["d1_databases"][0]["migrations_table"] = "other_log".into();
        let shop = with_files(sql_worker(&["db"], ""), shop);
        commit_workers(&daemon, [("member", other), ("shop", shop)]);
    };
    deploy(&[], &FILES[..1]);

    let history = wrangler("d1_migrations", &["0001_users.sql"]);
    let (succeeded, progress) = import_around(&daemon, &history, || deploy(&FILES[1..2], &[]));
    assert!(!succeeded, "{progress}");
    assert!(progress.contains(AGAIN), "{progress}");
    assert_eq!(names(&daemon, "db", "other_log"), ["0002_posts.sql"]);
    read(&daemon, "db", "SELECT * FROM posts");
}

#[test]
fn a_deploy_after_an_import_applies_only_what_the_dump_lacks() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let databases = ["alchemy", "wrangler", "both"];
    let deploy = |files| {
        let worker = with_files(sql_worker(&databases, ""), files);
        daemon.commit_artifact("shop", worker);
    };
    deploy(&FILES[..1]);

    let [first, second, third] = FILES.map(|file| file.0);
    let histories = [
        alchemy(&[first, second]),
        wrangler("d1_migrations", &[first, second]),
        alchemy(&[first, second]) + &wrangler("d1_migrations", &["0000_stale.sql"]),
    ];
    for (db, history) in databases.iter().zip(histories) {
        let output = imported(&daemon, false, db, &format!("{history}{DATA}"), &[]);
        let warnings = stderr(&output);
        assert!(warnings.contains(second), "{db}: {warnings}");
        assert!(!warnings.contains(first), "{db}: {warnings}");
        assert_eq!(names(&daemon, db, "d1_migrations"), [first, second], "{db}");
    }
    for files in [&FILES[..1], &FILES[..2]] {
        deploy(files);
        for db in databases {
            assert_eq!(names(&daemon, db, "d1_migrations"), [first, second], "{db}");
            assert_eq!(read(&daemon, db, "SELECT id FROM users"), json!([[1]]));
        }
    }
    deploy(&FILES);
    for db in databases {
        let applied = names(&daemon, db, "d1_migrations");
        assert_eq!(applied, [first, second, third], "{db}");
        read(&daemon, db, "SELECT * FROM tags");
    }
    // Alchemy's table is data like any other.
    for db in ["alchemy", "both"] {
        let kept = "SELECT id, hash, name, applied_at FROM __alchemy_migrations";
        assert_eq!(
            read(&daemon, db, kept),
            json!([
                [1, "ab12", first, "2026-01-01 00:00:00"],
                [2, "ab12", second, "2026-01-01 00:00:00"]
            ])
        );
    }
}

#[test]
fn an_app_without_migrations_takes_the_dumps_history() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let databases = ["with", "without"];
    daemon.commit_artifact("shop", sql_worker(&databases, ""));

    // Files are recorded by their own names, and a row may have none.
    let history = "('a', 'sql/0002_posts.sql'), ('a', NULL), ('a', ''), ('a', '0001_users.sql')";
    let history = format!(
        "{}INSERT INTO __alchemy_migrations (hash, name) VALUES {history};",
        alchemy(&[])
    );
    imported(&daemon, false, "with", &format!("{history}{DATA}"), &[]);
    let order = ["0002_posts.sql", "0001_users.sql"];
    assert_eq!(names(&daemon, "with", "d1_migrations"), order);
    let other = "CREATE TABLE other (id INTEGER PRIMARY KEY); INSERT INTO other VALUES (1);";
    imported(&daemon, false, "without", other, &[]);
    let tables = "SELECT name FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'";
    assert_eq!(read(&daemon, "without", tables), json!([["other"]]));

    let worker = with_files(sql_worker(&databases, ""), &FILES[..2]);
    daemon.commit_artifact("shop", worker);
    assert_eq!(names(&daemon, "with", "d1_migrations"), order);
    let applied = names(&daemon, "without", "d1_migrations");
    assert_eq!(applied, ["0001_users.sql", "0002_posts.sql"]);
    // The import made the same table as the deploy.
    let definition = "SELECT sql FROM sqlite_schema WHERE name = 'd1_migrations'";
    assert_eq!(
        read(&daemon, "with", definition),
        read(&daemon, "without", definition)
    );
}

#[test]
fn a_history_is_kept_under_the_databases_own_table() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let deploy = |files| {
        let mut worker = with_files(sql_worker(&["db"], ""), files);
        worker["config"]["d1_databases"][0]["migrations_table"] = "applied".into();
        daemon.commit_artifact("shop", worker);
    };
    deploy(&FILES[..1]);

    let [first, second, _] = FILES.map(|file| file.0);
    let dump = wrangler("d1_migrations", &["0000_stale.sql"])
        + &wrangler("applied", &[first, second])
        + DATA;
    imported(&daemon, false, "db", &dump, &[]);
    assert_eq!(names(&daemon, "db", "applied"), [first, second]);
    deploy(&FILES[..2]);
    assert_eq!(names(&daemon, "db", "applied"), [first, second]);
    let other = names(&daemon, "db", "d1_migrations");
    assert_eq!(other, ["0000_stale.sql"], "ordinary data");
}

#[test]
fn a_dump_that_may_lack_applied_migrations_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let databases = ["db", "next", "long"];
    let worker = with_files(sql_worker(&databases, ""), &FILES[..2]);
    daemon.commit_artifact("shop", worker);
    let [first, second, _] = FILES.map(|file| file.0);
    let before = state(&daemon, "db");

    let lacking = alchemy(&[first]) + DATA;
    let assumed = import(&daemon, false, "db", &lacking, ASSUME);
    assert_eq!(assumed.status.code(), Some(1), "{}", stderr(&assumed));
    let error = refused(&daemon, "db", &lacking);
    assert!(!error.contains("loading"), "{error}");
    assert!(error.contains(second) && !error.contains(first), "{error}");
    assert!(error.contains("migrate the Cloudflare database"), "{error}");
    assert!(error.contains("export it again"), "{error}");
    // As Alchemy's oldest releases wrote it.
    let unknown = "CREATE TABLE d1_migrations (id TEXT PRIMARY KEY, applied_at TEXT NOT NULL);
        INSERT INTO d1_migrations VALUES ('0001_users.sql', '');";
    for history in ["", unknown, &wrangler("d1_migrations", &[])] {
        let error = refused(&daemon, "db", &format!("{history}{DATA}"));
        assert!(error.contains("--assume-migrated"), "{error}");
        assert!(error.contains(first) && error.contains(second), "{error}");
    }
    assert_eq!(state(&daemon, "db"), before);

    // Another table may still hold a history, and this one is only data.
    let next = unknown.replace("d1_migrations", "__alchemy_migrations")
        + &wrangler("d1_migrations", &[first, second])
        + DATA;
    imported(&daemon, false, "next", &next, &[]);
    assert_eq!(names(&daemon, "next", "d1_migrations"), [first, second]);
    let kept = read(&daemon, "next", "SELECT id FROM __alchemy_migrations");
    assert_eq!(kept, json!([[first]]));

    let history = "SELECT id, name, applied_at FROM d1_migrations ORDER BY id";
    let applied = read(&daemon, "db", history);
    let output = imported(&daemon, false, "db", &format!("{unknown}{DATA}"), ASSUME);
    let warnings = stderr(&output);
    assert!(warnings.contains("\"d1_migrations\""), "{warnings}");
    assert_eq!(read(&daemon, "db", history), applied);
    assert_eq!(read(&daemon, "db", "SELECT id FROM users"), json!([[1]]));

    // Names of more bytes than a statement may have.
    let long = |number| format!("{number:04}_{}.sql", "x".repeat(200));
    let more = "WITH RECURSIVE n(n) AS (SELECT 3 UNION ALL SELECT n + 1 FROM n WHERE n < 1000)
        INSERT INTO d1_migrations (name)
        SELECT printf('%04d_%s.sql', n, replace(hex(zeroblob(100)), '0', 'x')) FROM n";
    read(&daemon, "long", more);
    let mut all = vec![first.to_owned(), second.to_owned()];
    all.extend((3..=1001).map(long));
    let all: Vec<_> = all.iter().map(String::as_str).collect();
    let dump = wrangler("d1_migrations", &all) + DATA;
    imported(&daemon, false, "long", &dump, &[]);
    assert_eq!(names(&daemon, "long", "d1_migrations"), all);
}

#[test]
fn workers_that_disagree_on_the_tracking_table_are_told_so() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let workers = ["first", "shop"].map(|script| {
        let mut worker = sql_worker(&["db"], "");
        worker["config"]["d1_databases"][0]["migrations_table"] = format!("{script}_log").into();
        (script, worker)
    });
    commit_workers(&daemon, workers);

    let both = |dump: &str| {
        let error = refused(&daemon, "db", dump);
        assert!(error.contains("\"first_log\""), "{error}");
        assert!(error.contains("\"shop_log\""), "{error}");
    };
    both(DATA);
    for table in ["first_log", "shop_log"] {
        let made = wrangler(table, &[]);
        read(&daemon, "db", made.trim());
    }
    both(DATA);
    read(&daemon, "db", "DROP TABLE first_log");
    let dump = wrangler("shop_log", &["0001_users.sql"]) + DATA;
    imported(&daemon, false, "db", &dump, &[]);
    assert_eq!(names(&daemon, "db", "shop_log"), ["0001_users.sql"]);
}

#[test]
fn a_tracking_table_that_another_worker_declares_is_left_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let mut shop = with_files(sql_worker(&["db"], ""), &FILES[..1]);
    shop["config"]["d1_databases"][0]["migrations_table"] = "shop_log".into();
    // This one has no files, and takes the default table.
    commit_workers(
        &daemon,
        [("member", sql_worker(&["db"], "")), ("shop", shop)],
    );

    let dump = wrangler("d1_migrations", &["0001_users.sql"]) + DATA;
    for _ in 0..2 {
        let output = imported(&daemon, false, "db", &dump, &["--replace"]);
        let warnings = stderr(&output);
        let warning = "table \"d1_migrations\" is not imported";
        assert!(warnings.contains(warning), "{warnings}");
        let tables =
            "SELECT name FROM sqlite_schema WHERE name IN ('d1_migrations', 'shop_log', 'users')
             AND type = 'table' ORDER BY name";
        let kept = json!([["shop_log"], ["users"]]);
        assert_eq!(read(&daemon, "db", tables), kept);
        assert_eq!(names(&daemon, "db", "shop_log"), ["0001_users.sql"]);
    }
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
            ..config()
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
    let output = imported(&daemon, false, "db", &dump, &[]);
    let progress = stderr(&output);
    assert!(progress.contains("trying fewer"), "{progress}");
    let codes = "SELECT count(*), sum(CAST(substr(code, 1, 3) AS INTEGER)) FROM codes";
    assert_eq!(read(&daemon, "db", codes), json!([[ROWS, sum]]));
}
