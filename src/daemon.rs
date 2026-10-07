//! organismd: loads the config, checks celld (and `tailscaled`, when it
//! joins a tailnet), takes the Bucket lease, restores the Registry, serves
//! the API and Ingress, and drains every Node when it stops, or kills them
//! all when it loses the lease.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Extension;
use tokio::net::{TcpListener, UnixListener};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::bucket::Bucket;
use crate::celld::{self, Celld};
use crate::config::{self, Config, Credentials};
use crate::lease::Lease;
use crate::registry::Registry;
use crate::secrets::{self, Broker};
use crate::state::Stacks;
use crate::supervisor::Supervisor;
use crate::tailscale::{self, Tailscaled};
use crate::{api, ingress};

/// How long in-flight Ingress requests may take to finish once organismd
/// stops.
const INGRESS_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long in-flight API requests may take to finish once organismd is
/// asked to stop; longer than a Node's drain, so a delete usually finishes.
/// A client that stops reading can't hold organismd open past it, and an
/// interrupted delete finishes from its tombstone at the next start.
const API_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    celld::check_version(&config.celld.version)?;
    let credentials = Credentials::from_env()?;
    let tailscaled = match &config.tailscale {
        Some(settings) => {
            let secret = tailscale::secret_from_env()?;
            tailscale::check_version()?;
            let socket = tailscale::socket_path(&config.data_dir)?;
            Some(Arc::new(Tailscaled::new(
                settings.clone(),
                &config.data_dir,
                socket,
                secret,
                config.organism_id(),
            )?))
        }
        None => None,
    };
    let bucket = Bucket::new(&config, &credentials).context("configure the bucket client")?;
    let lease = Lease::acquire(
        bucket.clone(),
        &config.bucket,
        Duration::from_secs(config.lease.ttl_seconds),
    )
    .await?;
    // From the moment the lease is taken, so a slow startup can't outlive it.
    let renewal = lease.spawn_renewal();
    let served = serve(
        &config,
        credentials,
        bucket.fenced(lease.fence()),
        lease.clone(),
        tailscaled,
    )
    .await;
    renewal.abort();
    lease.release().await;
    served?;
    println!("organismd: stopped");
    Ok(())
}

/// Runs the Organism while organismd holds the Bucket lease. The moment the
/// lease's fence fires, in any phase, every Node of every App and
/// `tailscaled` are killed at once, with no handoff, and no Node starts
/// again.
async fn serve(
    config: &Config,
    credentials: Credentials,
    bucket: Bucket,
    lease: Arc<Lease>,
    tailscaled: Option<Arc<Tailscaled>>,
) -> anyhow::Result<()> {
    let fence = lease.fence();
    let celld = Celld::new(config, credentials)?;
    let remote = match config.api.listen {
        Some(address) => {
            let token = config::api_token_from_env()?;
            let listener = TcpListener::bind(address)
                .await
                .with_context(|| format!("listen on {address}"))?;
            // The API Service proxies to the bound address, bearer token
            // and all.
            if let Some(tailscaled) = &tailscaled {
                tailscaled.serve_api(listener.local_addr()?);
            }
            Some((listener, token))
        }
        None => None,
    };
    let broker = match &config.secrets {
        Some(settings) => {
            let identity = secrets::identity_from_env()?;
            let listener = TcpListener::bind(settings.listen)
                .await
                .with_context(|| format!("listen for secrets on {}", settings.listen))?;
            Some((listener, identity))
        }
        None => None,
    };
    let listener = bind_socket(&config.api.socket)?;
    let ingress_listener = TcpListener::bind(config.ingress.listen)
        .await
        .with_context(|| format!("listen for Ingress on {}", config.ingress.listen))?;
    let ingress_address = ingress_listener.local_addr()?;
    let registry = Registry::new(bucket.clone());
    let stacks = Arc::new(Stacks::new(bucket.clone()));
    let (broker_listener, identity) = broker.unzip();
    let origin = match &broker_listener {
        Some(listener) => Some(format!("http://{}", listener.local_addr()?)),
        None => None,
    };
    let secrets = Arc::new(Broker::new(bucket.clone(), identity, origin));
    let supervisor = Arc::new(
        Supervisor::new(
            celld,
            bucket,
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            registry.clone(),
            secrets,
        )
        .with_organism_id(config.organism_id())
        .with_port_range(config.celld.port_range)
        .with_tailscale(tailscaled.clone()),
    );
    // Only the lease holder is ever on the tailnet as the Organism's node.
    // Its Apps' services proxy straight to their Nodes.
    if let Some(tailscaled) = &tailscaled {
        tailscaled.start();
    }
    let killer = tokio::spawn({
        let fence = fence.clone();
        let lease = lease.clone();
        let supervisor = supervisor.clone();
        let tailscaled = tailscaled.clone();
        async move {
            fence.cancelled().await;
            if let Err(error) = lease.check() {
                eprintln!("organismd: {error:#}; killing every Node");
            }
            tokio::join!(supervisor.kill(), async {
                if let Some(tailscaled) = &tailscaled {
                    tailscaled.kill().await;
                }
            });
        }
    });

    // Served from before the first Node starts until the last one stops, so
    // a Worker can fetch its secrets whenever it runs.
    let broker = broker_listener.map(|listener| {
        if let Ok(address) = listener.local_addr() {
            println!("organismd: secret broker listening on {address}");
        }
        tokio::spawn(axum::serve(listener, api::broker(supervisor.clone())).into_future())
    });

    let served = async {
        let records = registry.load().await?;
        lease.check()?;
        tokio::select! {
            _ = supervisor.restore(records) => {}
            _ = fence.cancelled() => {}
        }
        lease.check()?;
        println!(
            "organismd: celld {} on bucket {}, API on {}, Ingress on {ingress_address}",
            config.celld.version,
            config.bucket,
            config.api.socket.display()
        );
        let health_checks = ingress::spawn_health_checks(supervisor.clone());
        let (stop_ingress, ingress_stopped) = tokio::sync::oneshot::channel::<()>();
        let mut ingress = tokio::spawn(
            axum::serve(ingress_listener, ingress::router(supervisor.clone()))
                .with_graceful_shutdown(async {
                    let _ = ingress_stopped.await;
                })
                .into_future(),
        );
        // Flips on a shutdown request or a fence, and stops both API
        // listeners and every running operator command.
        let (stop, stopping) = watch::channel(false);
        tokio::spawn({
            let fence = fence.clone();
            async move {
                tokio::select! {
                    _ = shutdown_requested() => {}
                    _ = fence.cancelled() => {}
                }
                let _ = stop.send(true);
            }
        });
        let stopping_api = stopping.clone();
        let router = api::router(supervisor.clone(), stacks)
            .layer(Extension(api::Stopping(stopping.clone())));
        let local = axum::serve(listener, router.clone())
            .with_graceful_shutdown(stopped(stopping.clone()))
            .into_future();
        let remote = async {
            let Some((listener, token)) = remote else {
                return Ok(());
            };
            println!(
                "organismd: remote API listening on {}",
                listener.local_addr()?
            );
            axum::serve(listener, api::remote(router, token))
                .with_graceful_shutdown(stopped(stopping))
                .await
        };
        // After a fence no response matters, so no request is waited for.
        let abandon = {
            let fence = fence.clone();
            let stopping = stopping_api.clone();
            async move {
                tokio::select! {
                    _ = fence.cancelled() => {}
                    _ = async {
                        stopped(stopping).await;
                        tokio::time::sleep(API_DRAIN_TIMEOUT).await;
                    } => {}
                }
            }
        };
        let served = tokio::select! {
            served = async { tokio::try_join!(local, remote) } => {
                served.map(|_| ()).context("serve the API")
            }
            () = abandon => Ok(()),
            stopped = &mut ingress => Err(match stopped {
                Ok(Ok(())) => anyhow::anyhow!("Ingress stopped unexpectedly"),
                Ok(Err(error)) => anyhow::Error::from(error).context("serve Ingress"),
                Err(error) => anyhow::Error::from(error).context("serve Ingress"),
            }),
        };

        let _ = stop_ingress.send(());
        if tokio::time::timeout(INGRESS_DRAIN_TIMEOUT, &mut ingress)
            .await
            .is_err()
        {
            ingress.abort();
        }
        health_checks.abort();
        served
    }
    .await;

    if !fence.is_cancelled() {
        // The tailnet sends no new requests, while Serve keeps proxying
        // those on their way until the Nodes have finished them.
        if let Some(tailscaled) = &tailscaled {
            tokio::select! {
                () = tailscaled.unadvertise() => {}
                _ = fence.cancelled() => {}
            }
        }
        println!("organismd: stopping every Node");
        // A drain that outlasts the lease becomes a kill.
        tokio::select! {
            _ = supervisor.shutdown() => {}
            _ = fence.cancelled() => {}
        }
    }
    if fence.is_cancelled() {
        supervisor.kill().await;
    }
    if let Some(tailscaled) = &tailscaled {
        if fence.is_cancelled() {
            tailscaled.kill().await;
        } else {
            tailscaled.stop().await;
        }
    }
    killer.abort();
    if let Some(broker) = broker {
        broker.abort();
    }
    let _ = std::fs::remove_file(&config.api.socket);
    match lease.check() {
        Err(error) => Err(error),
        Ok(()) => served,
    }
}

async fn stopped(mut stopping: watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stopping| *stopping).await;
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
