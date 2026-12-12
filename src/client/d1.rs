//! D1 commands against a running App over organismd's management socket.

use std::{path::Path, time::Duration};

use clap::Subcommand;
use hyper::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::json;

use super::apps::{app_path, print_json, request};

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

pub async fn run(
    socket: &Path,
    timeout: Duration,
    app: &str,
    command: Command,
) -> anyhow::Result<()> {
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
    let body = request(socket, timeout, method, &path, body).await?;
    print_json(&body, compact)
}
