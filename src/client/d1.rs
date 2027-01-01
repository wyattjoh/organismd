//! D1 commands against a running App, over organismd's socket or TCP API.

mod dump;
mod import;

use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use clap::Subcommand;
use hyper::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::json;

use super::apps::{app_path, print_json};
use super::connection::Connection;

#[derive(Subcommand)]
pub enum Command {
    /// Execute SQL against a D1 database bound by the App's Commit.
    Execute {
        /// The deployed D1 database identity.
        database: String,
        /// SQL to execute.
        #[arg(long)]
        command: String,
        /// Print compact JSON instead of pretty JSON.
        #[arg(long)]
        json: bool,
    },
    /// Load a Cloudflare D1 export into a database.
    ///
    /// The dump is a file that `wrangler d1 export <name> --remote --output
    /// <file>` wrote. It is checked in a private temporary database first,
    /// which needs about the dump's size in the temporary directory. Its rows
    /// then load into temporary tables beside the live ones while the App
    /// serves, and one transaction puts them in place, during which the
    /// App's queries wait. Until then the live data is unchanged.
    ///
    /// The import replaces the whole schema: afterwards the database holds the
    /// dump's tables, indexes, triggers and views, and no others. Anything that
    /// the App writes in the meantime is lost.
    ///
    /// An import is refused, with all the reasons at once, if the database
    /// holds rows (unless --replace), if it has tables that the dump lacks
    /// (unless --drop-missing), if the dump seems too large for the App's
    /// memory Ceiling (unless --force), if the dump holds no rows, and if it
    /// holds what D1 can't take, virtual tables, or rows that reference each
    /// other in a loop, or in a chain that D1 could not delete again. Migration
    /// histories don't count as rows. --check reports all of this, and the rows
    /// of each table, without writing. Some things end it at once, before it
    /// can report the rest: SQL in the dump that can't be loaded, a table or
    /// view of the dump named pragma_* or json_each, one of the database named
    /// pragma_table_list, pragma_table_info or pragma_foreign_key_list, and an
    /// App without a running Instance.
    ///
    /// The App's migration history becomes the dump's, so the next deploy
    /// applies only the migrations that the imported data lacks. The dump's is
    /// read from Alchemy's table, __alchemy_migrations, else from the
    /// database's own migrations table, else from Wrangler's, d1_migrations. A
    /// dump that lacks a migration the App has applied is refused: migrate the
    /// Cloudflare database and export it again. If a deploy or anything else
    /// changes the database's migrations or schema during the import, or its
    /// empty tables get rows before the load begins (unless --replace), the
    /// import fails and can be run again.
    ///
    /// Ctrl-C stops an import, which then removes its temporary tables and
    /// exits with 130 (143 after SIGTERM, 129 after SIGHUP, which a closed
    /// terminal sends), the live data unchanged. Once it is putting the tables
    /// in place it waits for the outcome instead and reports that. A second
    /// Ctrl-C exits at once.
    ///
    /// An import that fails, or that was killed, can be run again: the next one
    /// removes what it left. Of two imports at once one wins, usually the one
    /// that began last, and the other fails. Progress goes to standard error.
    /// If the connection is lost while the tables are put in place, the import
    /// asks D1 whether that took effect, and exits with 0 only if it did and
    /// the database still holds the dump's tables and row counts.
    Import {
        /// The deployed D1 database identity.
        database: String,
        /// The SQL file to import.
        dump: PathBuf,
        #[command(flatten)]
        options: import::Options,
    },
    /// Inspect the database's migration history.
    Migrations {
        #[command(subcommand)]
        command: Migrations,
    },
}

#[derive(Subcommand)]
pub enum Migrations {
    /// List applied migrations in application order.
    List {
        /// The deployed D1 database identity.
        database: String,
        /// Print compact JSON instead of pretty JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    /// How long a request waits for its answer unless the operator says.
    pub fn default_timeout(&self) -> Duration {
        match self {
            // Longer than organismd itself waits for D1, since its answer says
            // whether the SQL ran.
            Self::Import { .. } => Duration::from_secs(600),
            _ => Duration::from_secs(60),
        }
    }
}

/// The path of an operation on an App's database.
fn route(app: &str, database: &str, operation: &str) -> String {
    let database = utf8_percent_encode(database, NON_ALPHANUMERIC);
    format!("{}/d1/{database}/{operation}", app_path(app))
}

/// Answers with the exit code.
pub async fn run(connection: Connection, app: &str, command: Command) -> anyhow::Result<i32> {
    eprintln!("organismd: {connection}");
    let (database, method, operation, body, compact) = match command {
        Command::Import {
            database,
            dump,
            options,
        } => {
            return Ok(import::run(&connection, app, &database, &dump, &options).await);
        }
        Command::Execute {
            database,
            command,
            json,
        } => (
            database,
            Method::POST,
            "query",
            Some(json!({"sql": command})),
            json,
        ),
        Command::Migrations {
            command: Migrations::List { database, json },
        } => (database, Method::GET, "migrations", None, json),
    };
    let path = route(app, &database, operation);
    let body = body.map(|body| Bytes::from(body.to_string()));
    let body = super::success(connection.request(method, &path, body).await?)?;
    print_json(&body, compact)?;
    Ok(0)
}
