//! organismd: loads the config, checks celld, serves the API, and drains
//! every Node when it stops.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::api;
use crate::bucket::Bucket;
use crate::celld::{self, Celld};
use crate::config::{Config, Credentials};
use crate::supervisor::Supervisor;

pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    celld::check_version(&config.celld.version)?;
    let credentials = Credentials::from_env()?;
    let bucket = Bucket::new(&config, &credentials).context("configure the bucket client")?;
    let celld = Celld::new(&config, credentials)?;
    let listener = bind_socket(&config.api.socket)?;
    let supervisor = Arc::new(Supervisor::new(
        celld,
        bucket,
        config.bucket.clone(),
        config.data_dir.clone(),
    ));

    println!(
        "organismd: celld {} on bucket {}, API on {}",
        config.celld.version,
        config.bucket,
        config.api.socket.display()
    );
    let served = axum::serve(listener, api::router(supervisor.clone()))
        .with_graceful_shutdown(shutdown_requested())
        .await;

    println!("organismd: stopping every Node");
    supervisor.shutdown().await;
    let _ = std::fs::remove_file(&config.api.socket);
    served.context("serve the API")?;
    println!("organismd: stopped");
    Ok(())
}

fn bind_socket(path: &Path) -> anyhow::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("another organismd is already serving on {}", path.display());
        }
        std::fs::remove_file(path)
            .with_context(|| format!("remove stale socket {}", path.display()))?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
    // Anyone who can reach the socket controls the Organism.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", path.display()))?;
    Ok(listener)
}

async fn shutdown_requested() {
    let mut terminate = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}
