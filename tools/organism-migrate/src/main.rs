mod bucket;
mod database;
mod export;
mod import;
mod kv;
#[path = "../../../src/lease.rs"]
mod lease;

mod prune;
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
    /// Preview backed-up legacy LTX keys; applying is unsupported.
    Prune {
        #[command(flatten)]
        input: import::Input,
        #[command(flatten)]
        prune: prune::Input,
    },
    /// Preview restoring the legacy Registry of a never-deployed App.
    Rollback {
        #[command(flatten)]
        input: import::Input,
        /// Apply the restore instead of doing a read-only preview.
        #[arg(long, requires = "stopped_and_sealed")]
        confirm: bool,
        /// Attest all writers are stopped, celld is sealed, and the App never ran on workerd.
        #[arg(long)]
        stopped_and_sealed: bool,
        /// Match the stopped Organism's configured Bucket lease TTL.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(3..=86400))]
        lease_ttl_seconds: u64,
    },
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
        } => migrate(input, import::Operation::Import(lease_ttl_seconds)).await,
        Command::Verify(input) => migrate(input, import::Operation::Verify).await,
        Command::Prune { input, prune } => migrate(input, import::Operation::Prune(prune)).await,
        Command::Rollback {
            input,
            confirm,
            stopped_and_sealed: _,
            lease_ttl_seconds,
        } => {
            migrate(
                input,
                import::Operation::Rollback(confirm.then_some(lease_ttl_seconds)),
            )
            .await
        }
    };
    if let Err(error) = result {
        eprintln!("organism-migrate: {error:#}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn migrate(input: import::Input, operation: import::Operation) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30 * 60), import::run(input, operation))
        .await
        .map_err(|_| anyhow::anyhow!("offline migration timed out; do not start the App; retry after any Bucket lease has expired"))?
}
