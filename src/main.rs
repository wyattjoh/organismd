mod api;
mod app;
mod artifact;
mod bucket;
mod celld;
mod client;
mod config;
mod daemon;
mod http;
mod ingress;
mod lease;
mod registry;
mod supervisor;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Run several celld applications side by side on one host.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run organismd in the foreground.
    Daemon {
        /// The daemon's JSONC config file.
        #[arg(long, env = "ORGANISM_CONFIG", default_value_os_t = config::default_config_path())]
        config: PathBuf,
    },
    /// Show every App and its Nodes.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
        /// organismd's API socket.
        #[arg(long, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Daemon { config } => daemon::run(&config).await,
        Command::Status { json, socket } => client::status(&socket, json).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
