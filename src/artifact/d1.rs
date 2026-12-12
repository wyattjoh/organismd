//! D1 migrations an Artifact carries (ADR 0020): the `.sql` files of each
//! database its `config.d1_databases` declares, named by their path in the
//! project, inside that database's `migrations_dir` (`migrations` unless
//! set). Applying them in workerd is deferred to INFRA-451.

use serde_json::{Map, Value};

use super::Module;

/// celld's tracking table when a database sets no `migrations_table`.
const DEFAULT_TABLE: &str = "d1_migrations";
/// The directory a database's migrations are in when it sets no
/// `migrations_dir`.
const DEFAULT_DIR: &str = "migrations";

/// A `d1_databases` entry, as far as migrations go.
struct Declared<'a> {
    identity: &'a str,
    dir: String,
    table: &'a str,
}

fn declared(config: &Map<String, Value>) -> Result<Vec<Declared<'_>>, String> {
    let Some(entries) = config.get("d1_databases") else {
        return Ok(Vec::new());
    };
    let Value::Array(entries) = entries else {
        return Err("config.d1_databases: must be an array".to_string());
    };
    let mut declared = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("config.d1_databases[{index}]");
        let Some(name) = entry.get("database_name").and_then(Value::as_str) else {
            return Err(format!("{field}.database_name: a D1 database needs a name"));
        };
        if entry.get("migrations_pattern").is_some() {
            return Err(format!(
                "{field}.migrations_pattern: celld reads every .sql file in migrations_dir instead"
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
        if let Some(other) = (declared.iter()).find(|other: &&Declared| other.identity == identity)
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

/// Whether `name` is the plain identifier celld takes as a tracking table.
fn identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Checks the Artifact's `migrations` against its `config`: each a
/// `.sql` file directly inside a declared database's `migrations_dir`,
/// named with the numeric prefix celld orders them by, none used twice nor
/// one of `taken`, the project's other files.
pub(super) fn validate(
    config: &Map<String, Value>,
    migrations: &[Module],
    taken: &[&str],
) -> Result<(), String> {
    let declared = declared(config)?;
    let mut seen: Vec<&str> = Vec::with_capacity(migrations.len());
    for (index, migration) in migrations.iter().enumerate() {
        let field = format!("d1Migrations[{index}].name");
        let name = migration.name.as_str();
        super::validate_path(name).map_err(|error| format!("{field}: {error}"))?;
        if seen.contains(&name) || taken.contains(&name) {
            return Err(format!("{field}: {name:?} is used twice"));
        }
        seen.push(name);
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
        if !declared.iter().any(|database| database.dir == dir) {
            return Err(format!(
                "{field}: {name:?} is in no migrations_dir of a database config.d1_databases declares"
            ));
        }
    }
    Ok(())
}

/// Every database the Artifact gives migrations for, one per identity, in
/// declaration order. A database whose directory holds no file gives none.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn module(name: &str, content: &str) -> Module {
        Module {
            name: name.to_string(),
            content: content.to_string(),
        }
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
        assert_eq!(validate(&declared, &good, &["worker.js"]), Ok(()));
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
            let error = validate(&declared, &[module(name, "")], &["worker.js"]).unwrap_err();
            assert!(error.contains(why), "{name}: {error}");
        }
        let twice = [
            module("migrations/1_a.sql", ""),
            module("migrations/1_a.sql", ""),
        ];
        assert!(
            validate(&declared, &twice, &[])
                .unwrap_err()
                .contains("used twice")
        );
    }

    #[test]
    fn refuses_settings_celld_does_not_take() {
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
            let error = validate(&declared, &[], &[]).unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
        }
        let ambiguous = config(json!({ "d1_databases": [
            { "binding": "A", "database_name": "shop" },
            { "binding": "B", "database_name": "shop", "migrations_table": "other" },
        ] }));
        assert!(
            validate(&ambiguous, &[], &[])
                .unwrap_err()
                .contains("declared twice")
        );
    }
}
