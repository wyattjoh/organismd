use super::rows::Param;
use super::*;

/// What Cloudflare's export writes: children may come before their parents,
/// line breaks are replaced, and indexes, triggers and views come last.
const EXPORT: &str = r#"PRAGMA defer_foreign_keys=TRUE;
CREATE TABLE d1_migrations(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE);
INSERT INTO "d1_migrations" ("id","name") VALUES(1,'0001_init.sql');
CREATE TABLE IF NOT EXISTS "posts" (id INTEGER PRIMARY KEY, author INTEGER NOT NULL REFERENCES users(id), body TEXT, size INTEGER GENERATED ALWAYS AS (length(body)) STORED);
INSERT INTO "posts" ("id","author","body") VALUES(10,2,replace('a\nb','\n',char(10)));
INSERT INTO "posts" ("id","author","body") VALUES(11,1,'it''s');
CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);
INSERT INTO "users" ("id","name") VALUES(1,'ada');
INSERT INTO "users" ("id","name") VALUES(2,'bob');
DELETE FROM sqlite_sequence;
INSERT INTO "sqlite_sequence" ("name","seq") VALUES('d1_migrations',1);
INSERT INTO "sqlite_sequence" ("name","seq") VALUES('users',7);
ANALYZE sqlite_schema;
INSERT INTO "sqlite_stat1" ("tbl","idx","stat") VALUES('users',NULL,'2');
CREATE INDEX posts_author ON posts(author);
CREATE TRIGGER touched AFTER INSERT ON posts BEGIN UPDATE users SET name = name || '!' WHERE id = new.author; END;
CREATE VIEW authors AS SELECT name FROM users;
"#;

fn load(sql: impl Into<Vec<u8>>) -> anyhow::Result<Dump> {
    let dump = Dump::load(sql.into(), private_dir()?, &[])?;
    ensure!(dump.problems.is_empty(), dump.problems.join("\n"));
    Ok(dump)
}

fn refusal(sql: impl Into<Vec<u8>>) -> String {
    match load(sql) {
        Ok(_) => panic!("the dump was not refused"),
        Err(error) => format!("{error:#}"),
    }
}

/// A database with the limits that workerd sets.
fn d1() -> Connection {
    let d1 = Connection::open_in_memory().unwrap();
    d1.pragma_update(None, "foreign_keys", true).unwrap();
    for (limit, value) in [
        (Limit::SQLITE_LIMIT_LENGTH, 8 * 1024 * 1024 + 34),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 100_000),
        (Limit::SQLITE_LIMIT_COLUMN, 100),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 100),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 5),
        (Limit::SQLITE_LIMIT_VDBE_OP, 250_000),
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 100),
    ] {
        d1.set_limit(limit, value);
    }
    d1
}

fn send(d1: &Connection, statement: &Statement<'_>) {
    assert!(statement.sql.len() < 100_000, "{}", statement.sql.len());
    assert!(statement.params.len() <= 100);
    let params = statement.params.iter().map(|param| match param {
        Param::Text(text) => rusqlite::types::Value::Text(text.clone()),
        Param::Blob(blob) => rusqlite::types::Value::Blob(blob.clone()),
    });
    let sql = &statement.sql;
    d1.execute(sql, rusqlite::params_from_iter(params))
        .unwrap_or_else(|error| panic!("{error}: {}", &sql[..sql.len().min(300)]));
}

/// Imports a dump into an empty D1, `group` rows to a request.
fn import(dump: &Dump, group: usize) -> Connection {
    let d1 = d1();
    let stage = dump.stage("import_7_").unwrap();
    for table in &stage.tables {
        d1.execute_batch(&table.sql).unwrap();
    }
    for index in &stage.key_indexes {
        d1.execute_batch(&index.sql).unwrap();
    }
    let mut rows = stage.rows();
    loop {
        let group: Vec<_> = rows.by_ref().take(group).map(Result::unwrap).collect();
        if group.is_empty() {
            break;
        }
        for statement in stage.statements(&group) {
            send(&d1, &statement);
        }
    }
    for (table, staged) in dump.tables().iter().zip(&stage.tables) {
        let (from, to) = (quote(&staged.name), quote(&table.name));
        d1.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    }
    for index in &stage.key_indexes {
        d1.execute_batch(&format!("DROP INDEX {}", quote(&index.name)))
            .unwrap();
    }
    for object in [dump.indexes(), dump.views(), dump.triggers()].concat() {
        d1.execute_batch(&object.sql).unwrap();
    }
    let broken = d1.prepare("PRAGMA foreign_key_check").unwrap();
    assert!(!{ broken }.exists(()).unwrap());
    d1
}

/// Every value of a table with its storage class and bytes, in no order.
fn contents(connection: &Connection, table: &Table) -> Vec<Vec<String>> {
    let sql = format!("SELECT * FROM {}", quote(&table.name));
    let mut statement = connection.prepare(&sql).unwrap();
    let columns = statement.column_count();
    let rows = statement.query_map((), |row| {
        (0..columns)
            .map(|column| {
                Ok(match row.get_ref(column)? {
                    rusqlite::types::ValueRef::Real(real) => format!("Real({:x})", real.to_bits()),
                    value => format!("{value:?}"),
                })
            })
            .collect()
    });
    let mut rows: Vec<Vec<String>> = rows.unwrap().collect::<rusqlite::Result<_>>().unwrap();
    rows.sort();
    rows
}

/// Imports a dump and checks that every table arrived as it was loaded.
fn round_trip(sql: impl Into<Vec<u8>>) -> (Dump, Connection) {
    let dump = load(sql).unwrap();
    for group in [1, 1000] {
        let d1 = import(&dump, group);
        for table in dump.tables() {
            let expected = contents(&dump.connection, table);
            assert_eq!(expected.len() as u64, table.rows);
            assert!(contents(&d1, table) == expected, "table {:?}", table.name);
        }
    }
    let d1 = import(&dump, 7);
    (dump, d1)
}

/// The tables of the rows, in the order that they are sent.
fn order(dump: &Dump) -> Vec<&str> {
    let stage = dump.stage("t").unwrap();
    let rows = stage.rows().map(|row| row.unwrap().table);
    rows.map(|table| dump.tables()[table].name.as_str())
        .collect()
}

#[test]
fn an_export_is_read_and_recreated() {
    let (dump, d1) = round_trip(EXPORT);

    let tables: Vec<_> = (dump.tables().iter())
        .map(|table| (table.name.as_str(), table.rows, table.autoincrement))
        .collect();
    assert_eq!(
        tables,
        [
            ("d1_migrations", 1, Some(1)),
            ("posts", 2, None),
            ("users", 2, Some(7))
        ]
    );
    let columns: Vec<_> = (dump.tables()[1].columns.iter())
        .map(|column| (column.name.as_str(), column.generated))
        .collect();
    assert_eq!(
        columns,
        [
            ("id", false),
            ("author", false),
            ("body", false),
            ("size", true)
        ]
    );
    assert_eq!(dump.indexes()[0].name, "posts_author");
    assert_eq!(dump.indexes()[0].table, "posts");
    assert!(dump.triggers()[0].sql.starts_with("CREATE TRIGGER touched"));
    assert_eq!(dump.views()[0].name, "authors");
    assert_eq!(
        order(&dump),
        ["d1_migrations", "users", "users", "posts", "posts"]
    );

    let mut names = Vec::new();
    dump.read("d1_migrations", |row| {
        names.push(row.get::<_, String>("name")?);
        Ok(())
    })
    .unwrap();
    assert_eq!(names, ["0001_init.sql"]);

    let post: (String, i64) = d1
        .query_row("SELECT body, size FROM posts WHERE id = 10", (), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(post, ("a\nb".into(), 3));
}

#[test]
fn a_dump_of_the_sqlite3_shell_loads_too() {
    let sql = "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\nCREATE TABLE t (a);\nINSERT INTO t VALUES(1);\n";
    round_trip(format!("{sql}COMMIT;\n"));
    assert!(refusal(sql).contains("before the COMMIT"));
}

#[test]
fn an_export_may_clear_counters_that_no_table_uses() {
    let (dump, _) = round_trip("CREATE TABLE t (a); DELETE FROM sqlite_sequence;");
    assert_eq!(dump.tables()[0].autoincrement, None);
}

#[test]
fn staged_foreign_keys_point_at_the_staged_tables() {
    let dump = load(
        "CREATE TABLE child (id INTEGER PRIMARY KEY, up REFERENCES child(id), p REFERENCES \"the parent\"(id));
         CREATE TABLE \"the parent\" (id INTEGER PRIMARY KEY);",
    )
    .unwrap();
    let stage = dump.stage("import_7_").unwrap();
    assert_eq!(stage.tables[0].name, "import_7_0");
    assert_eq!(
        stage.tables[0].sql,
        "CREATE TABLE \"import_7_0\" (id INTEGER PRIMARY KEY, up REFERENCES \"import_7_0\"(id), p REFERENCES \"import_7_1\"(id))"
    );
    assert_eq!(dump.tables()[0].name, "child");
}

#[test]
fn a_parent_key_made_unique_by_an_index_has_one_before_the_rows() {
    let (dump, _) = round_trip(
        "CREATE TABLE c (x, y, FOREIGN KEY (x, y) REFERENCES p(a, b));
         INSERT INTO c VALUES (1, 2), (NULL, 9);
         CREATE TABLE p (a, b);
         INSERT INTO p VALUES (1, 2);
         CREATE UNIQUE INDEX p_key ON p(b, a);",
    );
    let stage = dump.stage("s").unwrap();
    assert_eq!(stage.key_indexes.len(), 1);
    assert_eq!(stage.key_indexes[0].name, "skey0");

    // The constraint compares by another collation than the column.
    round_trip(
        "CREATE TABLE p (a TEXT, UNIQUE (a COLLATE NOCASE));
         CREATE UNIQUE INDEX p_a ON p(a);
         CREATE TABLE c (a TEXT REFERENCES p(a));
         INSERT INTO p VALUES ('x'); INSERT INTO c VALUES ('x');",
    );
}

#[test]
fn rows_of_a_table_that_references_itself_go_parents_first() {
    round_trip(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER REFERENCES t(id));
         INSERT INTO t VALUES (1, 3), (2, 2), (3, 4), (4, NULL), (5, 1);",
    );
}

#[test]
fn rows_of_tables_that_reference_each_other_go_parents_first() {
    let (dump, _) = round_trip(
        "CREATE TABLE teams (name TEXT PRIMARY KEY, lead INTEGER REFERENCES people);
         CREATE TABLE people (id INTEGER PRIMARY KEY, team TEXT REFERENCES teams(name));
         CREATE TABLE badges (person INTEGER REFERENCES people(id));
         INSERT INTO badges VALUES (1), (2);
         INSERT INTO teams VALUES ('a', 1), ('b', NULL), ('c', 2);
         INSERT INTO people VALUES (1, 'b'), (2, 'a');",
    );
    assert_eq!(
        order(&dump),
        [
            "teams", "people", "teams", "people", "teams", "badges", "badges"
        ]
    );
}

#[test]
fn foreign_keys_match_as_sqlite_matches_them() {
    // Composite, without rowid, by another collation, affinity or case.
    round_trip(
        "CREATE TABLE t (a TEXT COLLATE NOCASE, b INT, up_b INT, up_a TEXT, PRIMARY KEY (b, a),
             FOREIGN KEY (up_a, up_b) REFERENCES T(a, b)) WITHOUT ROWID;
         INSERT INTO t VALUES ('x', 1, 2, 'Y'), ('y', 2, NULL, 'nobody'), ('z', 0, 1, 'X');
         CREATE TABLE n (code TEXT UNIQUE, up INTEGER REFERENCES n(code));
         INSERT INTO n VALUES ('1', 2), ('01', 1), ('2', NULL);
         CREATE TABLE \"row id\" (rowid TEXT PRIMARY KEY, _rowid_ REFERENCES \"row id\");
         INSERT INTO \"row id\" VALUES ('a', 'b'), ('b', NULL);",
    );
}

#[test]
fn a_loop_of_rows_is_refused_naming_its_tables() {
    let error = refusal(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, b REFERENCES b(id));
         CREATE TABLE b (id INTEGER PRIMARY KEY, a REFERENCES a(id), c REFERENCES c(id));
         CREATE TABLE c (id INTEGER PRIMARY KEY, a REFERENCES a(id), b REFERENCES b(id));
         INSERT INTO a VALUES (1, 1);
         INSERT INTO b VALUES (1, 1, NULL);
         INSERT INTO c VALUES (1, 1, NULL);",
    );
    assert!(
        error.contains("rows of tables \"a\" and \"b\" reference each other in a loop"),
        "{error}"
    );
    let error = refusal(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, up REFERENCES a(id));
         INSERT INTO a VALUES (1, 2), (2, 1);",
    );
    assert!(error.contains("rows of table \"a\" reference"), "{error}");
}

/// D1 follows no chain of more than 10 rows as it deletes them.
#[test]
fn a_chain_that_d1_could_never_delete_is_refused() {
    let chain = |tables: &str, rows: &str, length: usize| {
        format!(
            "{tables} CREATE TABLE n (n INTEGER PRIMARY KEY);
            INSERT INTO n WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < {length})
                SELECT n FROM n;
            {rows}"
        )
    };
    let pair = "CREATE TABLE a (id INTEGER PRIMARY KEY, up INTEGER NOT NULL REFERENCES b(id) ON DELETE CASCADE);
        CREATE TABLE b (id INTEGER PRIMARY KEY, up INTEGER REFERENCES a(id) ON DELETE CASCADE, top);";
    let pair_rows = "INSERT INTO a SELECT n, n - 1 FROM n WHERE n % 2 = 0;
        INSERT INTO b SELECT n, nullif(n - 1, 0), 0 FROM n WHERE n % 2;";
    // The second column can be set to NULL.
    load(chain(pair, pair_rows, 40)).unwrap();
    // Unless a change of it would cascade too.
    let keyed = pair.replace(
        "top)",
        "top); CREATE TABLE c (up INTEGER REFERENCES b(up)); CREATE UNIQUE INDEX b_up ON b(up)",
    );
    let tree = "CREATE TABLE t (a INTEGER NOT NULL, id INTEGER NOT NULL, up INTEGER NOT NULL, UNIQUE (a, id),
        FOREIGN KEY (a, up) REFERENCES t (a, id) ON DELETE CASCADE);";
    let tree_rows = "INSERT INTO t SELECT 1, n, max(n - 1, 1) FROM n;";
    for (tables, rows, named) in [
        (keyed.as_str(), pair_rows, "tables \"a\" and \"b\""),
        (tree, tree_rows, "table \"t\""),
    ] {
        load(chain(tables, rows, 10)).unwrap();
        let error = refusal(chain(tables, rows, 11));
        for part in [named, "11 rows", "ON DELETE CASCADE"] {
            assert!(error.contains(part), "{part}: {error}");
        }
        load(chain(&tables.replace("ON DELETE CASCADE", ""), rows, 40)).unwrap();
    }

    let own = "CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER NOT NULL REFERENCES t ON DELETE CASCADE, name);";
    let own_rows = "INSERT INTO t SELECT n, max(n - 1, 1), 'same' FROM n;";
    load(chain(own, own_rows, 40)).unwrap();
    // Rows that become their own parents may clash with their children.
    let unique = own.replace("name)", "name, UNIQUE (up, id))");
    refusal(chain(&unique, own_rows, 40));
}

#[test]
fn a_long_chain_of_rows_is_not_quadratic() {
    let rows = 100_000;
    let values: Vec<_> = (1..=rows)
        .map(|id| match id {
            1 => "(1,NULL)".into(),
            _ => format!("({id},{})", id - 1),
        })
        .collect();
    let values = values.iter().rev().cloned().collect::<Vec<_>>().join(",");
    let started = std::time::Instant::now();
    let dump = load(format!(
        "CREATE TABLE t (id TEXT PRIMARY KEY, up TEXT REFERENCES t(id)); INSERT INTO t VALUES {values};"
    ))
    .unwrap();
    let d1 = import(&dump, 500);
    let count: i64 = d1
        .query_row("SELECT count(*) FROM t", (), |row| row.get(0))
        .unwrap();
    assert_eq!(count, rows);
    // A scan of the table for each row would take many minutes.
    assert!(started.elapsed().as_secs() < 120, "{:?}", started.elapsed());
}

#[test]
fn every_kind_of_value_keeps_its_class_and_bytes() {
    let values = [
        "NULL",
        "-9223372036854775808",
        "9223372036854775807",
        "0",
        "1",
        "1.0",
        "-0.5",
        "0.1+0.2",
        "0.1",
        "-123456.789",
        "1e15",
        "1e22",
        "9007199254740993.0",
        "1.7976931348623157e308",
        "-2.2250738585072014e-308",
        "4.9e-324",
        "3.0e-310",
        "3.141592653589793",
        "6.02214076e23",
        "9e999",
        "-9e999",
        "x''",
        "x'00ff'",
        "''",
        "'it''s ? \"quoted\"'",
        "'é 漢 🦀'",
        "'1'",
        "char(13,10,9)",
        "CAST(x'610062' AS TEXT)",
        "CAST(x'00' AS TEXT)",
        "CAST(x'ff27fe' AS TEXT)",
    ];
    for declared in ["", "TEXT", "INTEGER", "REAL", "NUMERIC", "BLOB"] {
        let rows: Vec<_> = values.iter().map(|value| format!("({value})")).collect();
        round_trip(format!(
            "CREATE TABLE t (v {declared}); INSERT INTO t VALUES {};",
            rows.join(",")
        ));
    }
    let (_, d1) = round_trip("CREATE TABLE t (a, b); INSERT INTO t VALUES (1, 1.0);");
    let classes: (String, String) = d1
        .query_row("SELECT typeof(a), typeof(b) FROM t", (), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(classes, ("integer".into(), "real".into()));
}

#[test]
fn reals_of_any_size_are_exact() {
    // xorshift, for reals of every exponent.
    let mut bits = 0x9e37_79b9_7f4a_7c15_u64;
    let d1 = d1();
    for _ in 0..20_000 {
        bits ^= bits << 13;
        bits ^= bits >> 7;
        bits ^= bits << 17;
        let real = f64::from_bits(bits);
        if !real.is_finite() {
            continue;
        }
        let mut sql = String::from("SELECT ");
        rows::real_literal(&mut sql, real);
        let found: f64 = d1.query_row(&sql, (), |row| row.get(0)).unwrap();
        assert_eq!(found.to_bits(), real.to_bits(), "{sql}");
    }
}

#[test]
fn large_values_are_bound_and_small_ones_written() {
    let dump = "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b, c);
         INSERT INTO t VALUES
             (1, 'small', printf('%.*c', 2000000, 'x'), zeroblob(60000)),
             (2, CAST(zeroblob(150000) AS TEXT), 'y', 1.5);";
    let (dump, _) = round_trip(dump);
    let stage = dump.stage("s").unwrap();
    let rows: Vec<_> = stage.rows().map(Result::unwrap).collect();
    assert!(rows[0].size() > 2_000_000);
    let statements = stage.statements(&rows);
    assert_eq!(statements.len(), 1);
    assert_eq!(
        statements[0].sql,
        "INSERT INTO \"s0\" (\"id\",\"a\",\"b\",\"c\") VALUES (1,'small',?,unhex(?)),(2,CAST(unhex(?) AS TEXT),'y',1.5)"
    );
    assert_eq!(
        statements[0].params[1],
        &Param::Text("00".repeat(60_000)),
        "a blob goes as hex"
    );

    // Hex of this one is more than D1 takes as a value.
    let (dump, _) = round_trip("CREATE TABLE t (a); INSERT INTO t VALUES (randomblob(5000000));");
    let stage = dump.stage("s").unwrap();
    let rows: Vec<_> = stage.rows().map(Result::unwrap).collect();
    assert!(matches!(
        stage.statements(&rows)[0].params[0],
        Param::Blob(_)
    ));
}

#[test]
fn a_row_of_many_medium_values_fits_a_statement() {
    let columns: Vec<_> = (0..100).map(|column| format!("c{column}")).collect();
    let values = vec!["printf('%.*c', 5000, 'x')"; 100].join(",");
    let reals = vec!["4.9e-324"; 100].join(",");
    round_trip(format!(
        "CREATE TABLE t ({}); INSERT INTO t VALUES ({values}), ({values}), ({reals});",
        columns.join(",")
    ));
}

#[test]
fn rows_can_be_sent_again_in_smaller_groups() {
    let values: Vec<_> = (0..30_000).map(|number| format!("({number})")).collect();
    let values = values.join(",");
    let dump = load(format!(
        "CREATE TABLE t (a); INSERT INTO t VALUES {values};"
    ))
    .unwrap();
    let stage = dump.stage("s").unwrap();
    let rows: Vec<_> = stage.rows().map(Result::unwrap).collect();
    let whole = stage.statements(&rows);
    assert_eq!(whole.len(), 3);
    let (left, right) = rows.split_at(rows.len() / 2);
    let halves = [stage.statements(left), stage.statements(right)].concat_sql();
    let whole = [whole].concat_sql();
    assert_eq!(halves, whole);
}

trait ConcatSql {
    /// The values of every statement, as one list.
    fn concat_sql(&self) -> String;
}

impl<const N: usize> ConcatSql for [Vec<Statement<'_>>; N] {
    fn concat_sql(&self) -> String {
        let values = (self.iter().flatten())
            .map(|statement| statement.sql.split_once(" VALUES ").unwrap().1);
        values.collect::<Vec<_>>().join(",")
    }
}

#[test]
fn tables_of_sqlite_and_workerd_are_left_out() {
    let (dump, _) = round_trip(
        "CREATE TABLE t (a); CREATE TABLE _cf_KV (key TEXT PRIMARY KEY, value BLOB) WITHOUT ROWID;
         INSERT INTO _cf_KV VALUES ('a', x'00');
         CREATE INDEX kv ON _cf_KV(value); ANALYZE;",
    );
    assert_eq!(dump.tables().len(), 1);
    assert!(dump.indexes().is_empty());
    let error =
        refusal("CREATE TABLE _cf_KV (k PRIMARY KEY); CREATE TABLE t (k REFERENCES _cf_KV);");
    assert!(
        error.contains("\"_cf_KV\", which an import leaves out"),
        "{error}"
    );
}

#[test]
fn a_table_can_be_left_out_and_still_be_read() {
    let sql = format!("{EXPORT}CREATE INDEX applied ON d1_migrations(name);");
    let dump = Dump::load(
        sql.into(),
        private_dir().unwrap(),
        &["D1_Migrations".into()],
    )
    .unwrap();
    let names: Vec<_> = (dump.tables().iter())
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(names, ["posts", "users"]);
    assert_eq!(dump.indexes().len(), 1);
    assert_eq!(order(&dump), ["users", "users", "posts", "posts"]);
    let mut rows = 0;
    dump.read("d1_migrations", |_| {
        rows += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn sql_that_reaches_outside_the_database_is_refused_by_name() {
    let outside = tempfile::tempdir().unwrap();
    let path = outside.path().join("out.sqlite");
    let path = path.display();
    for (sql, name) in [
        (
            format!("ATTACH '{path}' AS out"),
            "line 2: the dump uses ATTACH",
        ),
        ("DETACH main".into(), "DETACH"),
        (format!("VACUUM INTO '{path}'"), "VACUUM"),
        ("VACUUM".into(), "VACUUM"),
        (
            "CREATE VIRTUAL TABLE v USING fts5(a)".into(),
            "a virtual table (fts5)",
        ),
        ("SELECT load_extension('x')".into(), "load_extension()"),
        ("PRAGMA journal_mode=DELETE".into(), "PRAGMA journal_mode"),
        ("PRAGMA writable_schema=ON".into(), "PRAGMA writable_schema"),
        (
            format!("PRAGMA temp_store_directory='{}'", outside.path().display()),
            "PRAGMA temp_store_directory",
        ),
        (
            "CREATE TABLE p AS SELECT * FROM pragma_database_list".into(),
            "PRAGMA database_list",
        ),
        ("CREATE TEMP TABLE x (a)".into(), "TEMP objects"),
        ("SAVEPOINT s".into(), "SAVEPOINT"),
        ("ROLLBACK".into(), "ROLLBACK"),
    ] {
        let error = refusal(format!("CREATE TABLE t (a);\n{sql};"));
        assert!(error.contains(name), "{sql}: {error}");
    }
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn foreign_keys_are_not_enforced_while_loading() {
    round_trip(
        "PRAGMA foreign_keys=ON; PRAGMA defer_foreign_keys=FALSE;
         CREATE TABLE c (p REFERENCES p(id)); INSERT INTO c VALUES (1);
         CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1);",
    );
}

#[test]
fn broken_sql_is_refused_with_its_line() {
    let error = refusal("CREATE TABLE t (a);\n-- a comment\n\nINSERT INTO t VALUES (1;\n");
    assert!(
        error.contains("line 2: near \";\": syntax error"),
        "{error}"
    );
    let error = refusal("CREATE TABLE t (a);\nINSERT INTO t VALUES ('cut");
    assert!(error.starts_with("line 2: "), "{error}");
    let error = refusal("CREATE TABLE t (a);\nINSERT INTO t VALUES (?);");
    assert!(error.contains("line 2: a parameter stands"), "{error}");
    let error = refusal("CREATE TABLE t (a);\nINSERT INTO t VALUES ('a\0b');");
    assert!(
        error.contains("line 2: the dump holds a NUL character"),
        "{error}"
    );
}

#[test]
fn broken_foreign_keys_are_refused_naming_the_tables() {
    let error = refusal(
        "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (p REFERENCES p(id));
         INSERT INTO c VALUES (1), (2), (NULL);",
    );
    assert!(
        error.contains("table \"c\" references rows that \"p\" does not have, 2 times"),
        "{error}"
    );
    let error = refusal("CREATE TABLE c (p REFERENCES gone(id)); INSERT INTO c VALUES (NULL);");
    assert!(
        error.contains("table \"c\" has rows and references \"gone\""),
        "{error}"
    );
    round_trip("CREATE TABLE c (p REFERENCES gone(id));");
    let error = refusal("CREATE TABLE p (id); CREATE TABLE c (p REFERENCES p(id));");
    assert!(error.contains("\"c\" referencing \"p\""), "{error}");
}

#[test]
fn what_d1_has_no_room_for_is_refused_naming_the_table() {
    let columns: Vec<_> = (0..101).map(|column| format!("c{column}")).collect();
    let error = refusal(format!("CREATE TABLE wide ({});", columns.join(",")));
    assert!(error.contains("table \"wide\" has 101 columns"), "{error}");

    let error = refusal(
        "CREATE TABLE big (a, b); INSERT INTO big VALUES (zeroblob(5000000), zeroblob(5000000));",
    );
    assert!(
        error.contains("table \"big\" has a row of 10000018 bytes"),
        "{error}"
    );
    round_trip("CREATE TABLE big (a); INSERT INTO big VALUES (zeroblob(8388000));");

    let error = refusal(format!(
        "CREATE TABLE t (a); CREATE VIEW long AS SELECT '{}';",
        "x".repeat(100_000)
    ));
    assert!(error.contains("view \"long\" takes"), "{error}");
}

#[test]
fn a_dump_cannot_stand_in_for_what_sqlite_says_of_it() {
    for sql in [
        "CREATE TABLE pragma_page_count (page_count); INSERT INTO pragma_page_count VALUES (0);",
        "CREATE VIEW PRAGMA_table_list AS SELECT 1 AS wr;",
        "CREATE TABLE t (a); ALTER TABLE t RENAME TO pragma_foreign_key_list;",
        "CREATE TABLE Json_each (a); INSERT INTO Json_each VALUES (1);",
    ] {
        let error = refusal(sql);
        assert!(
            error.contains("a name that SQLite uses for itself"),
            "{error}"
        );
    }
    round_trip("CREATE TABLE pragmatic (a); INSERT INTO pragmatic VALUES (1);");
}

#[test]
fn every_problem_of_a_dump_that_loads_is_named_once() {
    let columns: Vec<_> = (0..1500).map(|column| format!("c{column}")).collect();
    let long = "x".repeat(100_000);
    let error = refusal(format!(
        "CREATE TABLE wide ({});
         CREATE TABLE big (a, b); INSERT INTO big VALUES (zeroblob(5000000), zeroblob(5000000));
         CREATE TABLE a (id INTEGER PRIMARY KEY, up REFERENCES a(id));
         INSERT INTO a VALUES (1, 2), (2, 1), (3, 99);
         CREATE TABLE b (id INTEGER PRIMARY KEY, up REFERENCES b(id));
         INSERT INTO b VALUES (1, 2), (2, 1);
         CREATE TABLE lost (a REFERENCES gone(id), b REFERENCES gone(id));
         INSERT INTO lost VALUES (1, 1);
         CREATE TABLE one (a DEFAULT '{long}'); CREATE TABLE two (a DEFAULT '{long}');
         CREATE VIEW long AS SELECT '{long}';",
        columns.join(",")
    ));
    for part in [
        "table \"wide\" has 1500 columns",
        "table \"big\" has a row",
        "table \"a\" references rows that \"a\" does not have",
        "rows of table \"a\" reference each other",
        "rows of table \"b\" reference each other",
        "references \"gone\"",
        "table \"one\" takes",
        "table \"two\" takes",
        "view \"long\" takes",
    ] {
        assert_eq!(error.matches(part).count(), 1, "{part}: {error}");
    }
    assert_eq!(error.matches("\"lost\"").count(), 1, "{error}");

    let error = refusal(
        "CREATE TABLE p (id); CREATE TABLE c (p REFERENCES p(id));
         CREATE TABLE d (p REFERENCES p(id)); CREATE TABLE q (id INTEGER PRIMARY KEY);
         CREATE TABLE e (q REFERENCES q(id)); INSERT INTO e VALUES (1);",
    );
    for part in [
        "\"c\" referencing \"p\"",
        "\"d\" referencing \"p\"",
        "table \"e\" references",
    ] {
        assert_eq!(error.matches(part).count(), 1, "{part}: {error}");
    }
}

#[test]
fn the_private_files_are_ours_alone_and_go_with_the_dump() {
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dump = load(EXPORT).unwrap();
    let dir = dump._dir.path().to_owned();
    assert_eq!(mode(&dir), 0o700);
    let files: Vec<_> = (std::fs::read_dir(&dir).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|file| mode(file) == 0o600));
    drop(dump);
    assert!(!dir.exists());

    let dump = load(EXPORT).unwrap();
    let dir = dump._dir.path().to_owned();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _dump = dump;
        panic!("while importing");
    }));
    assert!(panicked.is_err());
    assert!(!dir.exists());
}

#[test]
fn a_dump_is_opened_by_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    std::fs::write(&path, EXPORT).unwrap();
    let open = |path: &Path| Dump::open(path, private_dir().unwrap(), &[]);
    assert_eq!(open(&path).unwrap().tables().len(), 3);
    let Err(error) = open(&dir.path().join("none.sql")) else {
        panic!("there is no such dump");
    };
    assert!(format!("{error:#}").contains("none.sql"));
}
