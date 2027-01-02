mod access;
mod api;
mod app;
mod app_config;
mod artifact;
mod bucket;
mod client;
mod config;
mod daemon;
mod deploys;
mod filter_capnp;
mod frames_capnp;
mod http;
mod layout;
mod lease;
mod log;
mod metrics;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import route will use the rest")
)]
mod objects;
mod outbound;
mod process;
mod public;
mod registry;
mod sandbox;
mod secrets;
mod state;
mod storage;
mod supervisor;
mod tailnet_policy;
mod tailscale;
mod token;
mod way_back;
mod workerd;
mod workerd_capnp;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Run several workerd applications side by side on one host.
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
    /// Work on Apps' stored data while organismd is stopped.
    Layout {
        #[command(subcommand)]
        command: way_back::Command,
    },
    /// Show every App and its Instances.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
        /// organismd's API socket.
        #[arg(long, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
    },
    /// Inspect, update, or permanently delete an existing App.
    App {
        #[command(subcommand)]
        command: client::apps::Command,
        /// organismd's API socket.
        #[arg(long, global = true, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
        /// Maximum seconds for each API request (confirmation time excluded).
        #[arg(long, global = true, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
    /// Mint, list, or revoke the TCP API's tokens.
    Token {
        #[command(subcommand)]
        command: client::tokens::Command,
        /// organismd's API socket.
        #[arg(long, global = true, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
        /// Maximum seconds for each API request.
        #[arg(long, global = true, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
    /// What the tailnet needs from its operator.
    Tailnet {
        #[command(subcommand)]
        command: client::tailnet::Command,
        /// organismd's API socket.
        #[arg(long, global = true, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
    },
    /// Make one App's outbound calls; only organismd runs this.
    #[command(hide = true)]
    OutboundFilter(outbound::Args),
    /// Query a D1 database, import a dump, or list its applied migrations.
    D1 {
        app: String,
        #[command(subcommand)]
        command: client::d1::Command,
        /// organismd's API socket. Without it, ORGANISM_URL (with
        /// ORGANISM_API_TOKEN) names the TCP API, else ORGANISM_SOCKET the
        /// socket, else the default socket is used.
        #[arg(long, global = true)]
        socket: Option<PathBuf>,
        /// Maximum seconds for each API request [default: 60, or 600 for import].
        #[arg(long, global = true, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: Option<u64>,
    },
    /// Export an App's Durable Objects to a file, and import them.
    Do {
        app: String,
        #[command(subcommand)]
        command: client::objects::Command,
        /// organismd's API socket. Without it, ORGANISM_URL (with
        /// ORGANISM_API_TOKEN) names the TCP API, else ORGANISM_SOCKET the
        /// socket, else the default socket is used.
        #[arg(long, global = true)]
        socket: Option<PathBuf>,
        /// Maximum seconds to wait for organismd to send or take anything more.
        #[arg(long, global = true, default_value_t = client::objects::TIMEOUT_SECONDS, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
    /// Copy Durable Objects out of a Worker on Cloudflare; organismd takes no part.
    Cloudflare {
        #[command(subcommand)]
        command: client::cloudflare::Command,
    },
    /// Read and manage KV namespaces bound by an App.
    Kv {
        app: String,
        #[command(subcommand)]
        command: client::operator::Kv,
        /// organismd's API socket.
        #[arg(long, global = true, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
        /// Maximum seconds for each API request.
        #[arg(long, global = true, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
    /// Read and manage R2 buckets bound by an App.
    R2 {
        app: String,
        #[command(subcommand)]
        command: client::operator::R2,
        /// organismd's API socket.
        #[arg(long, global = true, env = "ORGANISM_SOCKET", default_value_os_t = config::default_socket())]
        socket: PathBuf,
        /// Maximum seconds for each API request.
        #[arg(long, global = true, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
    },
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::OutboundFilter(args) => outbound::main(&args.socket),
        command => run(command),
    }
}

#[tokio::main]
async fn run(command: Command) -> ExitCode {
    let result = match command {
        Command::OutboundFilter(_) => unreachable!("main runs it on a runtime of its own"),
        Command::Daemon { config } => daemon::run(&config).await.map(|()| 0),
        Command::Layout { command } => way_back::run(command).await,
        Command::Status { json, socket } => client::status(&socket, json).await.map(|()| 0),
        Command::Tailnet { command, socket } => {
            client::tailnet::run(&socket, command).await.map(|()| 0)
        }
        Command::D1 {
            app,
            command,
            socket,
            timeout_seconds,
        } => {
            let inputs = client::connection::Inputs::from_env(socket);
            let timeout = timeout_seconds.map(std::time::Duration::from_secs);
            let timeout = timeout.unwrap_or_else(|| command.default_timeout());
            match client::connection::resolve(inputs, timeout) {
                Ok(connection) => client::d1::run(connection, &app, command).await,
                Err(error) => Err(error),
            }
        }
        Command::Do {
            app,
            command,
            socket,
            timeout_seconds,
        } => {
            let inputs = client::connection::Inputs::from_env(socket.clone());
            let timeout = std::time::Duration::from_secs(timeout_seconds);
            match client::connection::resolve(inputs, timeout) {
                Ok(connection) => client::objects::run(
                    connection,
                    socket.as_deref(),
                    timeout_seconds,
                    &app,
                    command,
                )
                .await
                .map(|()| 0),
                Err(error) => Err(error),
            }
        }
        Command::Cloudflare { command } => Ok(client::cloudflare::run(command).await),
        Command::Kv {
            app,
            command,
            socket,
            timeout_seconds,
        } => client::operator::kv(
            &socket,
            std::time::Duration::from_secs(timeout_seconds),
            &app,
            command,
        )
        .await
        .map(|()| 0),
        Command::R2 {
            app,
            command,
            socket,
            timeout_seconds,
        } => client::operator::r2(
            &socket,
            std::time::Duration::from_secs(timeout_seconds),
            &app,
            command,
        )
        .await
        .map(|()| 0),
        Command::App {
            command,
            socket,
            timeout_seconds,
        } => client::apps::run(
            &socket,
            std::time::Duration::from_secs(timeout_seconds),
            command,
        )
        .await
        .map(|()| 0),
        Command::Token {
            command,
            socket,
            timeout_seconds,
        } => client::tokens::run(
            &socket,
            std::time::Duration::from_secs(timeout_seconds),
            command,
        )
        .await
        .map(|()| 0),
    };
    match result {
        // Exit codes outside 0..=255 wrap the way a shell reports them.
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
