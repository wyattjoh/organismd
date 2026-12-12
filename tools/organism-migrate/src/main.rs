mod bucket;
mod database;
mod export;
mod import;
mod kv;
#[path = "../../../src/lease.rs"]
mod lease;

mod queue;
mod r2;
mod registry;
mod snapshot;
mod workflow;
mod snapshot_capnp {
    include!(concat!(env!("OUT_DIR"), "/snapshot_capnp.rs"));
}

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Offline celld export and workerd snapshot migration tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Restore one stopped App's sealed celld replicas into a new private directory.
    Export {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        #[arg(long, default_value = "us-east-1")]
        region: String,
        #[arg(long)]
        app: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Install and verify data for a stopped App, then publish an idle workerd Registry stub.
    Import {
        #[command(flatten)]
        input: import::Input,
        /// Match the stopped Organism's configured Bucket lease TTL.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(3..=86400))]
        lease_ttl_seconds: u64,
    },
    /// Read back offline data and the Registry handoff without writing.
    Verify(import::Input),
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let result = match Cli::parse().command {
        Command::Export {
            endpoint,
            bucket,
            region,
            app,
            out,
        } => {
            match tokio::time::timeout(
                Duration::from_secs(30 * 60),
                export::run(endpoint, bucket, region, app, out),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!(
                    "export timed out; do not use an output without a manifest"
                )),
            }
        }
        Command::Import {
            input,
            lease_ttl_seconds,
        } => migrate(input, Some(lease_ttl_seconds)).await,
        Command::Verify(input) => migrate(input, None).await,
    };
    if let Err(error) = result {
        eprintln!("organism-migrate: {error:#}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn migrate(input: import::Input, ttl: Option<u64>) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30 * 60), import::run(input, ttl))
        .await
        .map_err(|_| anyhow::anyhow!("offline migration timed out; do not start the App; retry after any Bucket lease has expired"))?
}
