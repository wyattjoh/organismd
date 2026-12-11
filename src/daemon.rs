//! organismd: loads the config, checks its packaged runtimes (and `tailscaled`,
//! when it joins a tailnet), takes the Bucket lease, restores the Registry, serves
//! the API, and drains every Node when it stops, or kills them all when it
//! loses the lease.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Extension;
use tokio::net::{TcpListener, UnixListener};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::access::ApiTokens;
use crate::api;
use crate::bucket::Bucket;
use crate::celld::{self, Celld};
use crate::config::{self, Config, Credentials, SandboxMode};
use crate::lease::Lease;
use crate::public::{self, Public};
use crate::registry::Registry;
use crate::sandbox::{self, Sandbox, SandboxView};
use crate::secrets::{self, Broker};
use crate::state::Stacks;
use crate::storage::{self, AppCredentials};
use crate::supervisor::Supervisor;
use crate::tailscale::{self, Tailscaled};
use crate::workerd;

/// How long in-flight API requests may take to finish once organismd is
/// asked to stop; longer than a Node's drain, so a delete usually finishes.
/// A client that stops reading can't hold organismd open past it, and an
/// interrupted delete finishes from its tombstone at the next start.
const API_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    // Before any credential is read: a non-dumpable organismd writes no core
    // dump, and another process of its user can neither ptrace it nor read
    // its memory or environment through /proc. celld processes exec, which
    // restores their own dumpability. macOS has no equivalent.
    // SAFETY: PR_SET_DUMPABLE only changes a flag of this process.
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_DUMPABLE, 0) == -1 {
            return Err(std::io::Error::last_os_error()).context("make organismd non-dumpable");
        }
    }
    let config = Config::load(config_path)?;
    secrets::refuse_identity_env()?;
    let celld_path = celld::locate()?;
    let sandbox = match config.sandbox.mode {
        SandboxMode::Landlock => Some(check_sandbox(&config, &celld_path)?),
        SandboxMode::None => None,
    };
    // Under the sandbox, `celld version` runs confined as a Node is, so a
    // host where celld can't run there refuses to start. workerd's runtime
    // version is checked separately against the package pin below.
    let check_dir = config.data_dir.join("sandbox-check");
    let ruleset = match &sandbox {
        Some((sandbox, _)) => Some(sandbox.prepare().await?.for_node(
            "",
            &check_dir,
            config.celld.port_range.first,
        )?),
        None => None,
    };
    let checked = celld::check_version(&celld_path, &config.celld.version, ruleset).await;
    let _ = std::fs::remove_dir_all(&check_dir);
    checked?;
    workerd::check_version()?;
    let sandbox_view = SandboxView {
        mode: config.sandbox.mode,
        abi: sandbox.as_ref().map(|(_, abi)| *abi),
    };
    match sandbox_view.abi {
        Some(abi) => println!("organismd: every Node runs in its own Landlock domain (ABI {abi})"),
        None => eprintln!(
            "organismd: sandbox.mode is \"none\": Nodes run unconfined, with organismd's uid and everything it can reach"
        ),
    }
    let credentials = Credentials::from_env()?;
    let sealer = config
        .secrets
        .as_ref()
        .map(|settings| secrets::load_identity(settings).map(secrets::Sealer::new))
        .transpose()?;
    let app_credentials = AppCredentials::new(&config, &credentials, sealer.as_ref())?;
    match &config.storage_credentials {
        None => eprintln!(
            "organismd: storageCredentials is unset, so every App's Nodes hold organismd's own bucket credentials, which reach every other App's Prefix and organismd's state; set storageCredentials.mode to \"prefix\", or to \"shared\" to keep this"
        ),
        Some(settings) => println!(
            "organismd: storage credentials: {}",
            serde_json::to_string(&settings.mode).unwrap_or_default()
        ),
    }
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
    let public = match &config.public {
        Some(settings) => {
            public::check(settings)?;
            Some(Arc::new(Public::new(settings.clone(), &config.data_dir)))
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
    // Issued credentials are kept, under the lease, beside the Brokered
    // secrets.
    let app_credentials = Arc::new(app_credentials.stored_in(bucket.clone().fenced(lease.fence())));
    let celld = Celld::new(&config, celld_path, app_credentials.clone())?;
    let checked = Checked {
        celld,
        credentials: app_credentials,
        own_credentials: credentials,
        sandbox: sandbox_view,
        tailscaled,
        public,
        sealer,
    };
    let served = serve(
        &config,
        checked,
        bucket.fenced(lease.fence()),
        lease.clone(),
    )
    .await;
    renewal.abort();
    lease.release().await;
    served?;
    println!("organismd: stopped");
    Ok(())
}

/// What [`run`] checked and built before it took the Bucket lease.
struct Checked {
    celld: Celld,
    /// The same as `celld`'s, for the startup check.
    credentials: Arc<AppCredentials>,
    /// organismd's own bucket credentials, for the store diagnosis.
    own_credentials: Credentials,
    sandbox: SandboxView,
    tailscaled: Option<Arc<Tailscaled>>,
    public: Option<Arc<Public>>,
    /// The secrets identity, when the config has a `secrets` section.
    sealer: Option<secrets::Sealer>,
}

/// Runs the Organism while organismd holds the Bucket lease. The moment the
/// lease's fence fires, in any phase, every Node of every App, `tailscaled`,
/// Pingap and `cloudflared` are killed at once, with no handoff, and no
/// Node starts again.
async fn serve(
    config: &Config,
    checked: Checked,
    bucket: Bucket,
    lease: Arc<Lease>,
) -> anyhow::Result<()> {
    let Checked {
        celld,
        credentials,
        own_credentials,
        sandbox: sandbox_view,
        tailscaled,
        public,
        sealer,
    } = checked;
    let fence = lease.fence();
    let admin_token = config::api_token_from_env();
    let remote = match config.api.listen {
        Some(address) => {
            let listener = TcpListener::bind(address)
                .await
                .with_context(|| format!("listen on {address}"))?;
            // The API Service proxies to the bound address, bearer token
            // and all.
            if let Some(tailscaled) = &tailscaled {
                tailscaled.serve_api(listener.local_addr()?);
            }
            Some(listener)
        }
        None => None,
    };
    let broker_listener = match &config.secrets {
        Some(settings) => Some(
            TcpListener::bind(settings.listen)
                .await
                .with_context(|| format!("listen for secrets on {}", settings.listen))?,
        ),
        None => None,
    };
    let listener = bind_socket(&config.api.socket)?;
    let registry = Registry::new(bucket.clone());
    let bucket_for_tokens = bucket.clone();
    let stacks = Arc::new(Stacks::new(bucket.clone(), sealer.clone()));
    let origin = match &broker_listener {
        Some(listener) => Some(format!("http://{}", listener.local_addr()?)),
        None => None,
    };
    let secrets = Arc::new(Broker::new(bucket.clone(), sealer, origin));
    // As bound, so a kernel-picked port counts too.
    let reserved = (remote.iter())
        .chain(&broker_listener)
        .map(|listener| listener.local_addr().map(|address| address.port()))
        .chain(config.loopback_endpoint_port().map(Ok))
        .collect::<std::io::Result<Vec<_>>>()?;
    // With the ports as bound, so a kernel-picked API port is denied too.
    let sandbox = match sandbox_view.mode {
        SandboxMode::Landlock => Some(Sandbox::new(sandbox::Settings {
            api_port: match &remote {
                Some(listener) => Some(listener.local_addr()?.port()),
                None => None,
            },
            broker_port: match &broker_listener {
                Some(listener) => Some(listener.local_addr()?.port()),
                None => None,
            },
            ..sandbox_settings(config, celld.program())
        })?),
        SandboxMode::None => None,
    };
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
        .with_reserved_ports(reserved)
        .with_sandbox(sandbox, sandbox_view)
        .with_roll_timeout(Duration::from_secs(config.celld.roll_timeout_seconds))
        .with_ltx_retention(config.celld.ltx_retention_seconds)
        .with_node_limits(config.celld.node_limits())
        .with_tailscale(tailscaled.clone())
        .with_public(public.clone())
        .with_state_reseal(stacks.resealing()),
    );
    // Only the lease holder is ever on the tailnet as the Organism's node.
    // Its Apps' services proxy straight to their Nodes.
    if let Some(tailscaled) = &tailscaled {
        tailscaled.start();
    }
    // Likewise only the lease holder runs the tunnel and its proxy.
    if let Some(public) = &public {
        public.start();
    }
    let killer = tokio::spawn({
        let fence = fence.clone();
        let lease = lease.clone();
        let supervisor = supervisor.clone();
        let tailscaled = tailscaled.clone();
        let public = public.clone();
        async move {
            fence.cancelled().await;
            if let Err(error) = lease.check() {
                eprintln!("organismd: {error:#}; killing every Node");
            }
            tokio::join!(
                supervisor.kill(),
                async {
                    if let Some(tailscaled) = &tailscaled {
                        tailscaled.kill().await;
                    }
                },
                async {
                    if let Some(public) = &public {
                        public.kill().await;
                    }
                }
            );
        }
    });

    // Before celld's storage test, so a start these refuse writes no probe
    // objects and waits for none. An error is answered inside `served`, so
    // everything started above is still taken down.
    let loaded = async {
        let records = registry.load().await?;
        let existing: Vec<_> = (records.iter())
            .filter(|record| !record.deleted)
            .map(|record| record.app.name.clone())
            .collect();
        storage::check_unset(config.storage_credentials.as_ref(), &existing)?;
        storage::check_existing_apps(config.storage().mode, &existing)?;
        anyhow::Ok(records)
    }
    .await;

    // Before the broker, so its readiness (and the Apps' wait for restore)
    // isn't stretched by it. celld's storage test writes outside the fenced
    // Bucket, so a fence ends it (dropping its process group kills it).
    if loaded.is_ok() {
        tokio::select! {
            () = supervisor.diagnose_store(&own_credentials) => {}
            _ = fence.cancelled() => {}
        }
    }

    // Served from before the first Node starts until the last one stops, so
    // a Worker can fetch its secrets whenever it runs.
    let broker = broker_listener.map(|listener| {
        if let Ok(address) = listener.local_addr() {
            println!("organismd: secret broker listening on {address}");
        }
        tokio::spawn(axum::serve(listener, api::broker(supervisor.clone())).into_future())
    });

    // Register synchronously before restore can start a child. A stop
    // during boot uses the same close/drain path as a stop of the API.
    let shutdown = shutdown_requested();
    let (stop, stopping) = watch::channel(false);
    let stop_watcher = tokio::spawn({
        let fence = fence.clone();
        async move {
            tokio::select! {
                _ = shutdown => {}
                _ = fence.cancelled() => {}
            }
            let _ = stop.send(true);
        }
    });

    let served = async {
        let records = loaded?;
        // Before any request is served, so the TCP API never answers with
        // some of its tokens missing.
        let tokens = Arc::new(ApiTokens::load(bucket_for_tokens, admin_token).await?);
        credentials.check().await?;
        lease.check()?;
        let managers: Vec<_> = (records.iter())
            .filter(|record| !record.deleted)
            .filter_map(|record| Some((record.app.name.clone(), record.managed_by.clone()?)))
            .collect();
        tokio::select! {
            biased;
            _ = fence.cancelled() => {}
            _ = stopped(stopping.clone()) => return Ok(()),
            _ = supervisor.restore(records) => {}
        }
        lease.check()?;
        // Seals State written before Redacted values were sealed, in the
        // background so a large journal doesn't hold up the API; its
        // writes are fenced like every other.
        let resealing = tokio::spawn({
            let stacks = stacks.clone();
            let fence = fence.clone();
            async move {
                tokio::select! {
                    () = stacks.reseal(managers) => {}
                    () = fence.cancelled() => {}
                }
            }
        });
        println!(
            "organismd: celld {} on bucket {}, API on {}",
            config.celld.version,
            config.bucket,
            config.api.socket.display()
        );
        let health_checks = supervisor.spawn_health_checks();
        // A shutdown request or fence stops both API listeners and the
        // operator commands already running through them.
        let stopping_api = stopping.clone();
        let router = api::router(supervisor.clone(), stacks, tokens.clone())
            .layer(Extension(api::Stopping(stopping.clone())));
        let local = axum::serve(listener, api::local(router.clone()))
            .with_graceful_shutdown(stopped(stopping.clone()))
            .into_future();
        let remote = async {
            let Some(listener) = remote else {
                return Ok(());
            };
            println!(
                "organismd: remote API listening on {}",
                listener.local_addr()?
            );
            axum::serve(listener, api::remote(router, tokens))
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
        };
        health_checks.abort();
        resealing.abort();
        served
    }
    .await;

    if !fence.is_cancelled() {
        // Every service stays advertised and served until the Nodes have
        // stopped, so their clients receive the responses to the requests
        // they finish, while celld turns new ones away with a 503.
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
    if let Some(public) = &public {
        if fence.is_cancelled() {
            public.kill().await;
        } else {
            public.stop().await;
        }
    }
    stop_watcher.abort();
    killer.abort();
    if let Some(broker) = broker {
        broker.abort();
    }
    let _ = std::fs::remove_file(&config.api.socket);
    lease.check()?;
    served
}

/// What every Node's sandbox is built from, with the configured listener
/// ports; [`serve`] replaces them with the bound ones.
fn sandbox_settings(config: &Config, celld: &Path) -> sandbox::Settings {
    let fixed = |address: Option<std::net::SocketAddr>| {
        address
            .map(|address| address.port())
            .filter(|port| *port != 0)
    };
    sandbox::Settings {
        port_range: config.celld.port_range,
        api_port: fixed(config.api.listen),
        broker_port: fixed(config.secrets.as_ref().map(|secrets| secrets.listen)),
        s3_port: config.loopback_endpoint_port(),
        celld: celld.to_path_buf(),
        data_dir: config.data_dir.clone(),
        read_paths: config.sandbox.read_paths.clone(),
        api_apps: config.sandbox.api_apps.clone(),
    }
}

/// Refuses to start a sandbox this host can't keep: no Landlock ABI 9, a
/// `celld.portRange` the kernel hands out as source ports, a grant that
/// holds `dataDir` or one of organismd's credentials. Returns the sandbox
/// as configured and the kernel's ABI.
fn check_sandbox(config: &Config, celld: &Path) -> anyhow::Result<(Sandbox, u32)> {
    let abi = sandbox::check_abi()?;
    sandbox::check_ephemeral(config.celld.port_range)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.data_dir)
        .with_context(|| format!("create dataDir {}", config.data_dir.display()))?;
    let sandbox = Sandbox::new(sandbox_settings(config, celld))?;
    let identity = config.secrets.as_ref().and_then(secrets::identity_file);
    let token = config
        .public
        .as_ref()
        .map(|public| public.tunnel_token_file.clone());
    // Not the config: it holds no credential, and a NixOS host keeps it in
    // the store, which every Node reads anyway.
    let private = [
        ("the secrets identity", identity),
        ("the Cloudflare Tunnel token", token),
        ("the API socket", Some(config.api.socket.clone())),
    ];
    for (what, path) in private {
        if let Some(path) = path {
            sandbox.check_private(what, &path)?;
        }
    }
    Ok((sandbox, abi))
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
    let mode = metadata.mode() & 0o777;
    if !metadata.is_dir() {
        bail!(
            "refusing the API socket directory {}: it is not a directory",
            dir.display()
        );
    }
    check_owned_by_us(
        &metadata,
        &format!("the API socket directory {}", dir.display()),
    )?;
    if mode & 0o077 != 0 {
        bail!(
            "refusing the API socket directory {}: its mode is {mode:04o}, but it must be private to its owner (0700)",
            dir.display()
        );
    }
    Ok(())
}

/// Refuses `what`, which `metadata` describes, unless organismd's own uid
/// owns it.
pub(crate) fn check_owned_by_us(metadata: &std::fs::Metadata, what: &str) -> anyhow::Result<()> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() != uid {
        bail!(
            "refusing {what}: it is owned by uid {}, not by organismd's uid {uid}",
            metadata.uid()
        );
    }
    Ok(())
}

fn shutdown_requested() -> impl Future<Output = ()> {
    let mut terminate = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
}
