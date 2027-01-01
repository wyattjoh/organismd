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
    /// Load a Cloudflare D1 export into a database without rows.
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
    /// the App writes in the meantime is lost. Only the App's own migration
    /// history stays as it is, and the dump's is not imported. A database whose
    /// tables hold rows is refused, and so is a dump with virtual tables or
    /// with rows that reference each other in a loop.
    ///
    /// Progress goes to standard error. An import that fails can be run again.
    Import {
        /// The deployed D1 database identity.
        database: String,
        /// The SQL file to import.
        dump: PathBuf,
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

pub async fn run(connection: Connection, app: &str, command: Command) -> anyhow::Result<()> {
    eprintln!("organismd: {connection}");
    let (database, method, operation, body, compact) = match command {
        Command::Import { database, dump } => {
            return import::run(&connection, app, &database, &dump).await;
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
    print_json(&body, compact)
}
