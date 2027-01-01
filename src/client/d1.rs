//! D1 commands against a running App, over organismd's socket or TCP API.

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import command will use it")
)]
mod dump;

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

pub async fn run(connection: Connection, app: &str, command: Command) -> anyhow::Result<()> {
    let (database, method, operation, body, compact) = match command {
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
    let database = utf8_percent_encode(&database, NON_ALPHANUMERIC);
    let path = format!("{}/d1/{database}/{operation}", app_path(app));
    eprintln!("organismd: {connection}");
    let body = body.map(|body| Bytes::from(body.to_string()));
    let body = super::success(connection.request(method, &path, body).await?)?;
    print_json(&body, compact)
}
