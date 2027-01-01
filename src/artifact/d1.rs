//! D1 migrations an Artifact carries (ADR 0020): the `.sql` files of each
//! database its `config.d1_databases` declares, named by their path in the
//! project, inside that database's `migrations_dir` (`migrations` unless set).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value};

use super::Module;

/// organismd's tracking table when a database sets no `migrations_table`.
const DEFAULT_TABLE: &str = "d1_migrations";
/// The directory a database's migrations are in when it sets no
/// `migrations_dir`.
const DEFAULT_DIR: &str = "migrations";

/// Creates a database's tracking table if it is missing. Keep the column
/// definitions unchanged (ADR 0020).
pub(crate) fn create_table(table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS \"{table}\" (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP);"
    )
}

/// The name that the tracking table records for a migration file.
pub(crate) fn recorded_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// A `d1_databases` entry, as far as migrations go.
pub(crate) struct Declared<'a> {
    pub(crate) identity: &'a str,
    pub(crate) dir: String,
    pub(crate) table: &'a str,
}

pub(crate) fn declared(config: &Map<String, Value>) -> Result<Vec<Declared<'_>>, String> {
    let Some(entries) = config.get("d1_databases") else {
        return Ok(Vec::new());
    };
    let Value::Array(entries) = entries else {
        return Err("config.d1_databases: must be an array".to_string());
    };
    let mut declared: Vec<Declared> = Vec::with_capacity(entries.len());
    let mut positions = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("config.d1_databases[{index}]");
        let Some(name) = entry.get("database_name").and_then(Value::as_str) else {
            return Err(format!("{field}.database_name: a D1 database needs a name"));
        };
        if entry.get("migrations_pattern").is_some() {
            return Err(format!(
                "{field}.migrations_pattern: organismd reads every .sql file in migrations_dir instead"
            ));
        }
        let table = match entry.get("migrations_table") {
            None => DEFAULT_TABLE,
            Some(Value::String(table)) if identifier(table) => table,
            Some(table) => {
                return Err(format!(
                    "{field}.migrations_table: {table} is not a plain identifier"
                ));
            }
        };
        let dir = match entry.get("migrations_dir") {
            None => DEFAULT_DIR.to_string(),
            Some(Value::String(dir)) => {
                let dir = dir.strip_prefix("./").unwrap_or(dir).trim_end_matches('/');
                super::validate_path(dir)
                    .map_err(|error| format!("{field}.migrations_dir: {error}"))?;
                dir.to_string()
            }
            Some(dir) => return Err(format!("{field}.migrations_dir: {dir} is not a path")),
        };
        let database_id = match entry.get("database_id") {
            None => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
            Some(id) => return Err(format!("{field}.database_id: {id} is not a database id")),
        };
        let identity = database_id.unwrap_or(name);
        let first = *positions.entry(identity).or_insert(declared.len());
        if let Some(other) = declared.get(first)
            && (other.dir != dir || other.table != table)
        {
            return Err(format!(
                "{field}: D1 database {name} is declared twice with different migrations_dir or migrations_table"
            ));
        }
        declared.push(Declared {
            identity,
            dir,
            table,
        });
    }
    Ok(declared)
}

/// Give the Wrangler-style workerd encoder the deployed database identity
/// for each staged binding. Preview overrides are for Wrangler's local dev,
/// not the App's database or its Operator/import identity (ADR 0020).
/// Only the candidate's in-memory Artifact copy is changed.
pub(crate) fn normalize_workerd_bindings(config: &mut Map<String, Value>) -> Result<(), String> {
    let identities: Vec<_> = declared(config)?
        .into_iter()
        .map(|db| db.identity.to_owned())
        .collect();
    if let Some(entries) = config.get_mut("d1_databases").and_then(Value::as_array_mut) {
        for (entry, identity) in entries.iter_mut().zip(identities) {
            let binding = entry.as_object_mut().expect("validated D1 declaration");
            binding.remove("preview_database_id");
            binding.insert("database_id".into(), Value::String(identity));
        }
    }
    Ok(())
}

/// Whether `name` is the plain identifier organismd takes as a tracking table.
fn identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Checks the Artifact's `migrations` against its `config`: each a
/// `.sql` file directly inside a declared database's `migrations_dir`,
/// named with the numeric prefix organismd orders them by, none used twice nor
/// one of `taken`, the project's other files.
pub(super) fn validate(
    config: &Map<String, Value>,
    migrations: &[Arc<Module>],
    taken: &HashSet<&str>,
) -> Result<(), String> {
    let declared = declared(config)?;
    let dirs: HashSet<&str> = (declared.iter())
        .map(|database| database.dir.as_str())
        .collect();
    let mut seen = HashSet::with_capacity(migrations.len());
    for (index, migration) in migrations.iter().enumerate() {
        let field = format!("d1Migrations[{index}].name");
        let name = migration.name.as_str();
        super::validate_path(name).map_err(|error| format!("{field}: {error}"))?;
        if taken.contains(name) || !seen.insert(name) {
            return Err(format!("{field}: {name:?} is used twice"));
        }
        let (dir, file) = name.rsplit_once('/').unwrap_or(("", name));
        if !file.to_ascii_lowercase().ends_with(".sql") {
            return Err(format!("{field}: {name:?} must end in .sql"));
        }
        let digits: String = file.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.parse::<u64>().is_err() {
            return Err(format!(
                "{field}: {name:?} must start with the number that orders it, as NNNN_description.sql"
            ));
        }
        if !dirs.contains(dir) {
            return Err(format!(
                "{field}: {name:?} is in no migrations_dir of a database config.d1_databases declares"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn module(name: &str, content: &str) -> Arc<Module> {
        Arc::new(Module {
            name: name.to_string(),
            content: content.to_string(),
        })
    }

    fn config(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn takes_sql_files_inside_a_declared_migrations_dir() {
        let declared = config(json!({ "d1_databases": [
            { "binding": "DB", "database_name": "shop" },
            { "binding": "LOGS", "database_name": "logs", "migrations_dir": "./db/logs/", "migrations_table": "log_migrations" },
        ] }));
        let good = [
            module("migrations/0001_init.sql", "CREATE TABLE a (n);"),
            module("db/logs/1_init.SQL", "CREATE TABLE b (n);"),
        ];
        let taken = HashSet::from(["worker.js"]);
        assert_eq!(validate(&declared, &good, &taken), Ok(()));
        for (name, why) in [
            ("migrations/init.sql", "start with the number"),
            ("migrations/0001_init.txt", "end in .sql"),
            ("elsewhere/0001_init.sql", "no migrations_dir"),
            ("migrations/nested/0001_init.sql", "no migrations_dir"),
            ("../0001_init.sql", "relative path"),
            (
                "migrations/99999999999999999999_big.sql",
                "start with the number",
            ),
            ("worker.js", "used twice"),
        ] {
            let error = validate(&declared, &[module(name, "")], &taken).unwrap_err();
            assert!(error.contains(why), "{name}: {error}");
        }
        let twice = [
            module("migrations/1_a.sql", ""),
            module("migrations/1_a.sql", ""),
        ];
        assert!(
            validate(&declared, &twice, &HashSet::new())
                .unwrap_err()
                .contains("used twice")
        );
    }

    #[test]
    fn refuses_settings_organismd_does_not_take() {
        for (entry, why) in [
            (
                json!({ "database_name": "shop", "migrations_table": "bad-name" }),
                "plain identifier",
            ),
            (
                json!({ "database_name": "shop", "migrations_pattern": "*.sql" }),
                "migrations_pattern",
            ),
            (
                json!({ "database_name": "shop", "migrations_dir": "../up" }),
                "migrations_dir",
            ),
        ] {
            let declared = config(json!({ "d1_databases": [entry] }));
            let error = validate(&declared, &[], &HashSet::new()).unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
        }
        let ambiguous = config(json!({ "d1_databases": [
            { "binding": "A", "database_name": "shop" },
            { "binding": "B", "database_name": "shop", "migrations_table": "other" },
        ] }));
        assert!(
            validate(&ambiguous, &[], &HashSet::new())
                .unwrap_err()
                .contains("declared twice")
        );
    }
}
