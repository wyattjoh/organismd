//! organismd: loads the config, checks its packaged runtimes (and `tailscaled`,
//! when it joins a tailnet), takes the Bucket lease, restores the Registry, serves
//! the API, and drains every Instance when it stops, or kills them all when it
//! loses the lease.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Extension;
use tokio::net::{TcpListener, UnixListener};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::access::ApiTokens;
use crate::api;
use crate::bucket::Bucket;
use crate::config::{self, Config, Credentials, LimitsMode, SandboxMode};
use crate::lease::Lease;
use crate::public::{self, Public};
use crate::registry::Registry;
use crate::sandbox::{self, Sandbox, SandboxView};
use crate::secrets;
use crate::state::Stacks;
use crate::storage::{self, AppCredentials, StorageAccess, endpoint::Endpoint};
use crate::supervisor::outbound::Filters;
use crate::supervisor::{Supervisor, Unsettled};
use crate::tailscale::{self, Tailscaled};
use crate::workerd;

/// How long in-flight API requests may take to finish once organismd is
/// asked to stop; longer than an Instance's drain, so a delete usually finishes.
/// A client that stops reading can't hold organismd open past it, and an
/// interrupted delete finishes from its tombstone at the next start.
const API_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Call before any credential is read: a non-dumpable organismd writes no core
/// dump, and another process of its user can neither ptrace it nor read
/// its memory or environment through /proc. children exec, which
/// restore their own dumpability. macOS has no equivalent.
pub(crate) fn forbid_dumps() -> anyhow::Result<()> {
    // SAFETY: PR_SET_DUMPABLE only changes a flag of this process.
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_DUMPABLE, 0) == -1 {
            return Err(std::io::Error::last_os_error()).context("make organismd non-dumpable");
        }
    }
    Ok(())
}

/// The bucket credentials in the environment, the secrets identity when
/// `config` has a `secrets` section, and the Apps' storage credentials.
pub(crate) fn load_credentials(
    config: &Config,
) -> anyhow::Result<(Credentials, Option<secrets::Sealer>, AppCredentials)> {
    let credentials = Credentials::from_env()?;
    let sealer = config
        .secrets
        .as_ref()
        .map(|settings| secrets::load_identity(settings).map(secrets::Sealer::new))
        .transpose()?;
    let apps = AppCredentials::new(config, &credentials, sealer.as_ref())?;
    Ok((credentials, sealer, apps))
}

/// Takes the Bucket lease, or refuses while another process may hold it.
/// Returns the bucket, its writes fenced by the lease, and the task that
/// renews it.
pub(crate) async fn take_lease(
    config: &Config,
    credentials: &Credentials,
) -> anyhow::Result<(Bucket, Arc<Lease>, JoinHandle<()>)> {
    let bucket = Bucket::new(config, credentials).context("configure the bucket client")?;
    let lease = Lease::acquire(
        bucket.clone(),
        &config.bucket,
        Duration::from_secs(config.lease.ttl_seconds),
    )
    .await?;
    // From the moment the lease is taken, so a slow startup can't outlive it.
    let renewal = lease.spawn_renewal();
    Ok((bucket.fenced(lease.fence()), lease, renewal))
}

pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    forbid_dumps()?;
    let config = Config::load(config_path)?;
    secrets::refuse_identity_env()?;
    let workerd_path = workerd::locate()?;
    let cgroup_parent = match config.limits.mode {
        LimitsMode::Cgroup => Some(workerd::cgroup::delegated_parent().context(
            "limits.mode is cgroup; delegate a cgroup v2 memory subtree or set limits.mode to none",
        )?),
        LimitsMode::None => None,
    };
    let sandbox = match config.sandbox.mode {
        SandboxMode::Landlock => Some(check_sandbox(&config, &workerd_path)?),
        SandboxMode::None => None,
    };
    workerd::check_version()?;
    ensure_private_dir(
        "the directory of files to import",
        &crate::supervisor::imports_dir(&config.data_dir),
    )?;
    let sandbox_view = SandboxView {
        mode: config.sandbox.mode,
        abi: sandbox.as_ref().map(|(_, abi)| *abi),
    };
    match sandbox_view.abi {
        Some(abi) => {
            println!("organismd: every Instance runs in its own Landlock domain (ABI {abi})")
        }
        None => eprintln!(
            "organismd: sandbox.mode is \"none\": Instances run unconfined, with organismd's uid and everything it can reach"
        ),
    }
    match &cgroup_parent {
        Some(parent) => println!(
            "organismd: Instance memory limits use delegated cgroup v2 subtree {}",
            parent.display()
        ),
        None => eprintln!(
            "organismd: limits.mode is \"none\": Instances run without cgroup memory ceilings"
        ),
    }
    let (credentials, sealer, app_credentials) = load_credentials(&config)?;
    match &config.storage_credentials {
        None => eprintln!(
            "organismd: storageCredentials is unset, so every App's Instances hold organismd's own bucket credentials, which reach every other App's Prefix and organismd's state; set storageCredentials.mode to \"prefix\", or to \"shared\" to keep this"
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
            let socket_dir = tailscale::socket_dir(&config.data_dir);
            tailscale::ensure_socket_dir(&socket_dir)?;
            if settings.app_machines {
                tailscale::check_machine_sockets(&config.data_dir)?;
            }
            if let Some((sandbox, _)) = &sandbox {
                sandbox.check_private("the tailscaled socket directory", &socket_dir)?;
            }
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
    let (bucket, lease, renewal) = take_lease(&config, &credentials).await?;
    // Issued credentials are kept under the lease in the App's secrets namespace.
    let app_credentials = Arc::new(app_credentials.stored_in(bucket.clone()));
    let storage = StorageAccess::new(&config, app_credentials.clone());
    let unsettled = Arc::new(Unsettled::default());
    let checked = Checked {
        unsettled: unsettled.clone(),
        cgroup_parent,
        storage,
        workerd_path,
        credentials: app_credentials,
        sandbox: sandbox_view,
        tailscaled,
        public,
        sealer,
    };
    let served = serve(&config, checked, bucket, lease.clone()).await;
    renewal.abort();
    // It may still be recording the lease's version, which the release needs.
    let _ = renewal.await;
    if unsettled.any() && lease.check().is_ok() {
        eprintln!(
            "organismd: {}",
            lease.left_to_run_out("start organismd again")
        );
    } else {
        lease.release().await;
    }
    served?;
    println!("organismd: stopped");
    Ok(())
}

/// What [`run`] checked and built before it took the Bucket lease.
struct Checked {
    /// The Apps for which [`run`] keeps the lease from being released.
    unsettled: Arc<Unsettled>,
    cgroup_parent: Option<PathBuf>,
    storage: StorageAccess,
    /// The resolved workerd executable the sandbox grants.
    workerd_path: PathBuf,
    /// The same as `storage`'s, for the startup check.
    credentials: Arc<AppCredentials>,
    sandbox: SandboxView,
    tailscaled: Option<Arc<Tailscaled>>,
    public: Option<Arc<Public>>,
    /// The secrets identity, when the config has a `secrets` section.
    sealer: Option<secrets::Sealer>,
}

/// Runs the Organism while organismd holds the Bucket lease. The moment the
/// lease's fence fires, in any phase, every Instance of every App, `tailscaled`,
/// Pingap and `cloudflared` are killed at once, with no handoff, and no
/// Instance starts again.
async fn serve(
    config: &Config,
    checked: Checked,
    bucket: Bucket,
    lease: Arc<Lease>,
) -> anyhow::Result<()> {
    let Checked {
        unsettled,
        cgroup_parent,
        storage,
        workerd_path,
        credentials,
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
    let listener = bind_socket(&config.api.socket)?;
    let registry = Registry::new(bucket.clone());
    let bucket_for_tokens = bucket.clone();
    let own_bucket = bucket.clone();
    let stacks = Arc::new(Stacks::new(bucket.clone(), sealer.clone()));
    // As bound, so a kernel-picked port counts too.
    let api_address = remote.as_ref().map(TcpListener::local_addr).transpose()?;
    let reserved: Vec<u16> = api_address
        .map(|address| address.port())
        .into_iter()
        .chain(config.loopback_endpoint_port())
        .collect();
    // Pingap binds its own only later.
    let pingap = config.public.as_ref().map(|p| p.pingap.listen.port());
    let others: Vec<u16> = reserved.iter().copied().chain(pingap).collect();
    let endpoint = Endpoint::start(
        storage.clone(),
        config.port_range,
        &others,
        (*fence).clone(),
        {
            let lease = lease.clone();
            move |time| lease.holds_for(time)
        },
    )
    .await?;
    // With the ports as bound, so a kernel-picked API port is denied too.
    let settings = sandbox::Settings {
        api_port: api_address.map(|address| address.port()),
        endpoint_port: Some(endpoint.port()),
        ..sandbox_settings(config, &workerd_path)
    };
    // Whatever `sandbox.mode` is: the filter refuses what the Sandbox would.
    let filters = Filters::new(tailscale::socket_dir(&config.data_dir), &settings)?;
    let sandbox = match sandbox_view.mode {
        SandboxMode::Landlock => Some(Sandbox::new(settings)?),
        SandboxMode::None => None,
    };
    if let Some(tailscaled) = &tailscaled {
        tailscaled.keep_copies(tailscale::Copies::new(bucket.clone(), sealer.clone()));
    }
    let supervisor = Arc::new(
        Supervisor::new(
            storage,
            bucket,
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            registry.clone(),
            sealer,
        )
        .with_organism_id(config.organism_id())
        .with_unsettled(unsettled)
        .with_cgroup_parent(cgroup_parent)
        .with_port_range(config.port_range)
        .with_reserved_ports(reserved)
        .with_storage_endpoint(endpoint)
        .with_native_api(api_address, config.sandbox.api_apps.clone())
        .with_sandbox(sandbox, sandbox_view)
        .with_roll_timeout(Duration::from_secs(config.roll_timeout_seconds))
        .with_unready_restart(Duration::from_secs(config.unready_restart_seconds))
        .with_operator(
            Duration::from_secs(config.d1.migration_timeout_seconds),
            config.operator.max_body_bytes,
        )
        .with_max_request_body_bytes(config.limits.max_request_body_bytes)
        .with_tailscale(tailscaled.clone())
        .with_tailnet(config.tailscale.clone())
        .with_app_machines(
            (config.tailscale.as_ref()).is_some_and(|tailscale| tailscale.app_machines),
        )
        .with_filters(filters)
        .with_public(public.clone())
        .with_state_reseal(stacks.resealing()),
    );
    // Only the lease holder is ever on the tailnet as the Organism's node.
    // Its Apps' services proxy straight to their Instances.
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
                eprintln!("organismd: {error:#}; killing every Instance");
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

    // An error is answered inside `served`, so everything started above is
    // still taken down.
    let loaded = async {
        let records = registry.load().await?;
        let existing: Vec<_> = (records.iter())
            .filter(|record| !record.deleted)
            .map(|record| record.app.name.clone())
            .collect();
        storage::check_unset(config.storage_credentials.as_ref(), &existing)?;
        storage::check_existing_apps(config.storage().mode, own_bucket.store(), &existing).await?;
        anyhow::Ok(records)
    }
    .await;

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
        // Finishes a revocation that a crash cut short before the token's
        // Stack leases ended, in the background and without refusing the
        // start: until it succeeds, such a lease only runs out its TTL.
        let ending = tokio::spawn({
            let (stacks, tokens, fence) = (stacks.clone(), tokens.clone(), fence.clone());
            async move {
                tokio::select! {
                    ended = stacks.end_orphaned_leases(|id| tokens.holds(id)) => if let Err(error) = ended {
                        eprintln!(
                            "organismd: could not end the Stack leases of revoked API tokens: {}",
                            error.message()
                        );
                    },
                    () = fence.cancelled() => {}
                }
            }
        });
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
            "organismd: workerd {} on bucket {}, API on {}",
            workerd::version(),
            config.bucket,
            config.api.socket.display()
        );
        supervisor.spawn_workerd_secret_reconciliation();
        // A shutdown request or fence stops both API listeners and the
        // operator commands already running through them.
        let stopping_api = stopping.clone();
        let router = api::router(supervisor.clone(), stacks, tokens.clone());
        // Outermost, since each listener's own layers read it too.
        let signal = Extension(api::Stopping(stopping.clone()));
        let local = api::local(router.clone()).layer(signal.clone());
        let local = axum::serve(listener, local)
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
            axum::serve(listener, api::remote(router, tokens).layer(signal))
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
        resealing.abort();
        ending.abort();
        served
    }
    .await;

    if !fence.is_cancelled() {
        // Every service stays advertised and served until the Instances have
        // stopped, so their clients receive the responses to the requests
        // they finish, while workerd turns new ones away with a 503.
        println!("organismd: stopping every Instance");
        // A drain that outlasts the lease becomes a kill.
        tokio::select! {
            _ = supervisor.shutdown() => {}
            _ = fence.cancelled() => {}
        }
    }
    if fence.is_cancelled() {
        supervisor.kill().await;
    }
    // Beside the rest of the stop, so the lease waits no longer for it than
    // its own budget. A lost lease writes nothing.
    let save = async {
        if !fence.is_cancelled() {
            tokio::select! {
                () = supervisor.save_metrics() => {}
                () = fence.cancelled() => {}
            }
        }
    };
    let tailscale = async {
        if let Some(tailscaled) = &tailscaled {
            if fence.is_cancelled() {
                tailscaled.kill().await;
            } else {
                tailscaled.stop().await;
            }
        }
    };
    let publics = async {
        if let Some(public) = &public {
            if fence.is_cancelled() {
                public.kill().await;
            } else {
                public.stop().await;
            }
        }
    };
    tokio::join!(save, tailscale, publics);
    stop_watcher.abort();
    killer.abort();
    let _ = std::fs::remove_file(&config.api.socket);
    lease.check()?;
    served
}

/// What every Instance's sandbox is built from, with the configured listener
/// ports; [`serve`] replaces them with the bound ones.
fn sandbox_settings(config: &Config, workerd: &Path) -> sandbox::Settings {
    let fixed = |address: Option<std::net::SocketAddr>| {
        address
            .map(|address| address.port())
            .filter(|port| *port != 0)
    };
    sandbox::Settings {
        port_range: config.port_range,
        api_port: fixed(config.api.listen),
        pingap_port: config
            .public
            .as_ref()
            .map(|public| public.pingap.listen.port()),
        s3_port: config.loopback_endpoint_port(),
        store_port: config.endpoint_port(),
        endpoint_port: None,
        workerd: workerd.to_path_buf(),
        data_dir: config.data_dir.clone(),
        read_paths: config.sandbox.read_paths.clone(),
        api_apps: config.sandbox.api_apps.clone(),
    }
}

/// Refuses to start a sandbox this host can't keep: no Landlock ABI 9, a
/// `portRange` the kernel hands out as source ports, a grant that
/// holds `dataDir` or one of organismd's credentials. Returns the sandbox
/// as configured and the kernel's ABI.
fn check_sandbox(config: &Config, workerd: &Path) -> anyhow::Result<(Sandbox, u32)> {
    let abi = sandbox::check_abi()?;
    sandbox::check_ephemeral(config.port_range)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.data_dir)
        .with_context(|| format!("create dataDir {}", config.data_dir.display()))?;
    let sandbox = Sandbox::new(sandbox_settings(config, workerd))?;
    let identity = config.secrets.as_ref().and_then(secrets::identity_file);
    let token = config
        .public
        .as_ref()
        .map(|public| public.tunnel_token_file.clone());
    // Not the config: it holds no credential, and a NixOS host keeps it in
    // the store, which every Instance reads anyway.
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
    ensure_private_dir("the API socket directory", dir)?;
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

/// Anyone who can write a socket's directory can swap the socket for their
/// own, so `dir`, which `what` names, must be a directory only this user
/// controls. Missing directories are created with mode 0700; an existing one
/// must already be owned by this user and closed to everyone else.
pub(crate) fn ensure_private_dir(what: &str, dir: &Path) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let metadata =
        std::fs::symlink_metadata(dir).with_context(|| format!("inspect {}", dir.display()))?;
    let mode = metadata.mode() & 0o777;
    if !metadata.is_dir() {
        bail!("refusing {what} {}: it is not a directory", dir.display());
    }
    check_owned_by_us(&metadata, &format!("{what} {}", dir.display()))?;
    if mode != 0o700 {
        bail!(
            "refusing {what} {}: its mode is {mode:04o}, but it must be private to its owner (0700)",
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

/// Resolves on SIGTERM or SIGINT, which are caught from this call on.
pub(crate) fn shutdown_requested() -> impl Future<Output = ()> {
    let mut terminate = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
}
