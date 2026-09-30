//! organismd: loads the config, checks celld, serves the API, and drains
//! every Node when it stops.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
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
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_private_dir(dir)?;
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

/// Anyone who can write the socket's directory can swap the socket for their
/// own, so it must be a directory only this user controls. Missing
/// directories are created with mode 0700; an existing one must already be
/// owned by this user and closed to everyone else.
fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let metadata =
        std::fs::symlink_metadata(dir).with_context(|| format!("inspect {}", dir.display()))?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let mode = metadata.mode() & 0o777;
    if !metadata.is_dir() {
        bail!(
            "refusing the API socket directory {}: it is not a directory",
            dir.display()
        );
    }
    if metadata.uid() != uid {
        bail!(
            "refusing the API socket directory {}: it is owned by uid {}, not by organismd's uid {uid}",
            dir.display(),
            metadata.uid()
        );
    }
    if mode & 0o077 != 0 {
        bail!(
            "refusing the API socket directory {}: its mode is {mode:04o}, but it must be private to its owner (0700)",
            dir.display()
        );
    }
    Ok(())
}

async fn shutdown_requested() {
    let mut terminate = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}
