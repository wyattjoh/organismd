//! Preparing a workerd Instance without publishing it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, anyhow};

use super::{Error, Supervisor, change_shared, worker_access, workerd_worker_scripts};
use crate::app_config::ClassKeys;
use crate::artifact::{Artifact, assets};
use crate::metrics::Source;
use crate::registry::{Deployed, Record};
use crate::secrets::commit_sets::SecretBindings;
use crate::supervisor::outbound::Filter;
use crate::supervisor::{Entry, Placement, check_incarnation, not_found};
use crate::workerd::config::{
    AppConfigInput, ClassPlan, ClusterSettings, R2Store, ROUTER_SERVICE, SocketBindings,
    WorkerInput, encode_preflighted_app_config, restore_class_plan,
};
use crate::workerd::launcher::{
    CredentialsFile, Instance, InstanceSockets, InstanceSpec, SocketNames,
};
use crate::{token, workerd};

pub(in crate::supervisor) enum CandidateClasses {
    #[cfg(test)]
    Commit,
    Restore,
    SettingsRoll {
        same_block: bool,
    },
    Roll {
        plan: ClassPlan,
        same_block: bool,
    },
}

pub(in crate::supervisor) struct WorkerdCandidate<'a> {
    pub(in crate::supervisor) instance: Instance,
    pub(in crate::supervisor) port: u16,
    pub(in crate::supervisor) address_blocks: Vec<u16>,
    pub(in crate::supervisor) addresses: Vec<(String, u16)>,
    pub(in crate::supervisor) filter: Option<Arc<Filter>>,
    pub(in crate::supervisor) ceiling_mb: u64,
    pub(in crate::supervisor) version: String,
    /// What the Instance's CPU and memory samples are kept as.
    pub(in crate::supervisor) sampled_as: Source,
    pub(in crate::supervisor) class_keys: ClassKeys,
    pub(in crate::supervisor) sqlite_class_keys: BTreeSet<String>,
    // Held until the caller publishes the slot or kills and reaps the child.
    _reservation: PortReservation<'a>,
}

/// What [`Supervisor::reserve_workerd_slot`] reserved.
pub(in crate::supervisor) struct ReservedSlot<'a> {
    pub(in crate::supervisor) public: SocketAddr,
    pub(in crate::supervisor) cluster: SocketAddr,
    pub(in crate::supervisor) address_blocks: Vec<u16>,
    pub(in crate::supervisor) key: String,
    pub(in crate::supervisor) ceiling: u64,
    reservation: PortReservation<'a>,
}

pub(in crate::supervisor) struct PortReservation<'a> {
    supervisor: &'a Supervisor,
    app: String,
    created: u64,
}

impl Drop for PortReservation<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.supervisor.apps.lock().unwrap().get_mut(&self.app)
            && entry.created == self.created
        {
            entry.workerd_pending_port = None;
            entry.workerd_pending_blocks.clear();
            entry.workerd_roll = None;
            self.supervisor.changed.notify_one();
        }
    }
}

impl Supervisor {
    async fn reserve_workerd_slot(
        &self,
        record: &Record,
        same_block: bool,
        addresses: &[&str],
    ) -> Result<ReservedSlot<'_>, Error> {
        self.reserve_slot(record, same_block, addresses, crate::supervisor::live_in)
            .await
    }

    /// A slot for the Instance that copies the App's objects, as for any start
    /// of the App: its own, or one in another block when that can't be used. The
    /// App's Instance is gone, so none shares the block.
    pub(in crate::supervisor) async fn reserve_copier_slot(
        &self,
        record: &Record,
        addresses: &[&str],
    ) -> Result<ReservedSlot<'_>, Error> {
        self.reserve_slot(record, false, addresses, crate::supervisor::present_in)
            .await
    }

    async fn reserve_slot(
        &self,
        record: &Record,
        same_block: bool,
        addresses: &[&str],
        find: for<'a> fn(&'a BTreeMap<String, Entry>, &str) -> Result<&'a Entry, Error>,
    ) -> Result<ReservedSlot<'_>, Error> {
        // A CREATE holds `app_settings` from slot selection until its Entry is
        // visible. Only the slot selection/reservation, not child I/O, needs
        // to wait on that lock; other allocations then see the pending slot.
        let settings = tokio::select! {
            biased;
            _ = self.cleanup_stop.cancelled() => return Err(Error::Conflict("organismd is stopping".into())),
            _ = self.bucket.fence().cancelled() => return Err(Error::Conflict("organismd no longer holds the Bucket lease".into())),
            settings = self.app_settings.lock() => settings,
        };
        let app = &record.app.name;
        let refused = 'reserving: {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = find(&apps, app)?;
            check_incarnation(app, record.created, entry.created)?;
            let placement = if same_block {
                Placement::Stay(record.port)
            } else {
                Placement::Keep(record.port)
            };
            let (public, cluster) = self
                .instance_ports(&apps, app, record.generation, placement)
                .map_err(|error| crate::supervisor::start_failed(app, error))?;
            let address_blocks = match self.address_blocks(
                &apps,
                app,
                record.generation,
                public.port(),
                addresses,
                (&record.address_blocks, same_block),
            ) {
                Ok(blocks) => blocks,
                Err(error) => break 'reserving error,
            };
            let budgeted: Vec<_> = crate::supervisor::live(&apps).collect();
            let ceiling =
                crate::supervisor::resources::ceiling_mb(&self.budget, &budgeted, &record.app)
                    .map_err(Error::Conflict)?;
            let entry = apps.get_mut(app).ok_or_else(|| not_found(app))?;
            if entry.workerd_peer_key.is_none() {
                entry.workerd_peer_key =
                    Some(token::hex(&token::random::<32>().map_err(Error::Internal)?));
            }
            entry.workerd_pending_port = Some(public.port());
            entry.workerd_pending_blocks.clone_from(&address_blocks);
            return Ok(ReservedSlot {
                public,
                cluster,
                address_blocks,
                key: entry
                    .workerd_peer_key
                    .clone()
                    .expect("cluster key initialized"),
                ceiling,
                reservation: PortReservation {
                    supervisor: self,
                    app: app.clone(),
                    created: record.created,
                },
            });
        };
        // Explaining it may ask the tailnet node, so hold no lock meanwhile.
        drop(settings);
        Err(self.addresses_refused(app, addresses, refused).await)
    }

    /// Start an unpublished Instance from Artifacts already validated and loaded in Commit order.
    /// For restore, `deployed` is the Commit from `record`, and its existing class assignments
    /// must suffice. The caller owns the App's lifecycle lock and exclusive use of the generation
    /// directory and awaits this method to completion. Keep the candidate in
    /// scope until the App owns the slot or the unpublished child is reaped.
    pub(in crate::supervisor) async fn start_workerd_candidate(
        &self,
        record: &Record,
        deployed: &Deployed,
        artifacts: Vec<Arc<Artifact>>,
        classes: CandidateClasses,
        secrets: &SecretBindings,
    ) -> Result<WorkerdCandidate<'_>, Error> {
        self.launch_workerd_candidate(record, deployed, artifacts, classes, secrets, async {
            Ok(())
        })
        .await
    }

    pub(super) async fn launch_workerd_candidate(
        &self,
        record: &Record,
        deployed: &Deployed,
        artifacts: Vec<Arc<Artifact>>,
        classes: CandidateClasses,
        secrets: &SecretBindings,
        before_launch: impl Future<Output = Result<(), Error>>,
    ) -> Result<WorkerdCandidate<'_>, Error> {
        // The last guard before a process starts on the App's data.
        if let Some(reason) = crate::supervisor::layout_refusal(&record.app.name, record.layout) {
            return Err(Error::Conflict(reason));
        }
        if !record.is_workerd() {
            return Err(Error::Invalid(
                "candidate requires a workerd App record".into(),
            ));
        }
        if deployed.secrets.is_some() {
            return Err(Error::Invalid(
                "workerd does not support legacy token-based Commit secrets".into(),
            ));
        }
        self.require_access_sandbox(deployed)?;
        let app = &record.app.name;
        let mut router = worker_access::router_plan(app, deployed, self.max_request_body_bytes)?;
        // Only a Commit takes the setting up or drops it: any other start
        // brings back what the record says.
        let (own_listeners, filtered) = match &classes {
            CandidateClasses::Restore | CandidateClasses::SettingsRoll { .. } => {
                (!record.address_blocks.is_empty(), record.outbound_filter)
            }
            _ => (self.app_machines, self.app_machines),
        };
        // A machine leads to its Worker's own listener whatever the setting
        // says now.
        if own_listeners || record.machine.is_some() {
            router.addresses = deployed.addresses().collect();
        }
        let scripts = workerd_worker_scripts(app, deployed)?;
        if scripts.len() != artifacts.len() {
            return Err(Error::Internal(anyhow!(
                "loaded Artifact count does not match Commit"
            )));
        }
        for (script, artifact) in scripts.iter().zip(&artifacts) {
            if artifact
                .config
                .get("containers")
                .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            {
                return Err(Error::Invalid(format!(
                    "Worker {script}: workerd does not support config.containers"
                )));
            }
        }
        // Every Worker takes the same vars, so those naming one Artifact can
        // go on sharing it.
        let artifacts = change_shared(artifacts, |index, artifact| {
            let mut artifact = artifact.with_vars(&deployed.vars).map_err(Error::Invalid)?;
            crate::artifact::d1::normalize_workerd_bindings(&mut artifact.config)
                .map_err(|error| Error::Invalid(format!("Worker {}: {error}", scripts[index])))?;
            Ok(artifact)
        })?;
        let workers: Vec<_> = scripts
            .into_iter()
            .zip(&artifacts)
            .map(|(script, artifact)| WorkerInput { script, artifact })
            .collect();
        // Validate every manifest before using its paths or sizes. A directive's
        // digest bounds all its reads, including ordinary assets in other Workers.
        let mut directive_sizes = BTreeMap::new();
        for worker in &workers {
            let artifact = worker.artifact;
            assets::validate(&artifact.assets, artifact.config.get("assets"))
                .map_err(Error::Invalid)?;
            for asset in &artifact.assets {
                if assets::Directive::from_path(&asset.path).is_some()
                    && let Some(previous) =
                        directive_sizes.insert(asset.sha256.as_str(), asset.size as usize)
                    && previous != asset.size as usize
                {
                    return Err(Error::Invalid(format!(
                        "directive body {} has conflicting manifest sizes",
                        asset.sha256
                    )));
                }
            }
        }
        let same_block = matches!(
            &classes,
            CandidateClasses::Roll {
                same_block: true,
                ..
            } | CandidateClasses::SettingsRoll { same_block: true }
        );
        let mut class_plan = match classes {
            #[cfg(test)]
            CandidateClasses::Commit => {
                crate::workerd::config::preflight_class_update(&workers, &record.class_keys)
            }
            CandidateClasses::Restore | CandidateClasses::SettingsRoll { .. } => {
                restore_class_plan(&workers, &record.class_keys)
            }
            CandidateClasses::Roll { plan, .. } => Ok(plan),
        }
        .map_err(Error::Invalid)?;
        class_plan.retain_sqlite(&record.sqlite_class_keys);
        let mut sqlite_class_keys = record.sqlite_class_keys.clone();
        sqlite_class_keys.extend(class_plan.sqlite_keys().cloned());

        let generation = record.generation;
        let ReservedSlot {
            public,
            cluster,
            address_blocks,
            key,
            ceiling,
            reservation,
        } = self
            .reserve_workerd_slot(record, same_block, &router.addresses)
            .await?;
        let addresses: Vec<(String, u16)> = (router.addresses.iter())
            .map(|script| script.to_string())
            .zip(crate::supervisor::address_ports(
                &address_blocks,
                generation,
            ))
            .collect();
        // An earlier Instance of this generation could write anywhere in its
        // data directory, symlinks included, so organismd follows nothing it
        // left there.
        self.remove_generation(app, generation)
            .map_err(Error::Internal)?;
        let data_dir = self.instance_dir(app, generation);
        fs::create_dir_all(&data_dir).map_err(|error| Error::Internal(error.into()))?;
        let data_dir = data_dir
            .canonicalize()
            .map_err(|error| Error::Internal(error.into()))?;
        let assets_root = data_dir.join("assets");
        let fence = self.bucket.fence();
        let base = crate::lease::guard(fence, self.instance_base(app, record.created, filtered))
            .await
            .map_err(Error::Internal)?;
        let app_credentials = self.app_credentials(app).map_err(Error::Internal)?;
        // Absolute, since workerd runs in the data directory and `dataDir` may
        // be relative.
        let credentials_dir = self.credentials_dir(app, generation);
        let credentials_dir = fs::create_dir_all(&credentials_dir)
            .and_then(|()| credentials_dir.canonicalize())
            .map_err(|error| Error::Internal(error.into()))?;
        let credentials = CredentialsFile::new(
            &credentials_dir,
            &app_credentials.access_key_id,
            &app_credentials.secret_access_key,
            app_credentials.session_token.as_deref(),
        )
        .map_err(Error::Internal)?;
        let (store, region) = self.storage.storage_location();
        let fleet = self.fleet_bucket(app);
        let bucket = format!("s3://{fleet}");
        let (store_bucket, _) = fleet.split_once('/').expect("Fleet has an App Prefix");
        let r2_store = R2Store {
            endpoint: store.map(str::to_owned),
            bucket: store_bucket.to_owned(),
            prefix: app.clone(),
            region: region.to_owned(),
            credentials_dir: credentials_dir.clone(),
        };
        // The Instance keeps its cluster state through organismd's endpoint,
        // with a key of its own that is good for nothing else.
        let storage_access = (self.endpoint.as_ref())
            .map(|endpoint| endpoint.admit(app, store_bucket))
            .transpose()
            .map_err(Error::Internal)?;
        let (cluster_credentials, endpoint) = match &storage_access {
            Some(access) => (
                CredentialsFile::for_endpoint(&credentials_dir, access.key())
                    .map_err(Error::Internal)?,
                Some(access.url()),
            ),
            None => (credentials.clone(), store.map(str::to_owned)),
        };
        let mut bucket_options = vec![
            format!("aws_region={region}"),
            format!(
                "aws_credentials_file={}",
                cluster_credentials.path().display()
            ),
        ];
        if let Some(endpoint) = endpoint {
            bucket_options.push(format!("aws_endpoint={endpoint}"));
        }
        let directives = crate::lease::guard(fence, async {
            let mut directives = BTreeMap::new();
            for worker in workers
                .iter()
                .filter(|worker| worker.artifact.config.contains_key("assets"))
            {
                let dir = assets_root.join(worker.script);
                fs::create_dir_all(dir.join(assets::DIRECTORY))?;
                let text = self
                    .write_assets(worker.artifact, &dir, &directive_sizes)
                    .await?;
                if !text.is_empty() {
                    directives.insert(worker.script, text);
                }
            }
            workerd::config::prepare_storage_dirs(&data_dir)
                .context("prepare workerd storage directories")?;
            Ok(directives)
        })
        .await
        .map_err(Error::Internal)?;
        let socket_names = SocketNames {
            public: "public".into(),
            operator: "operator".into(),
        };
        let console_api = self.native_api_for(app).filter(|_| {
            workers
                .iter()
                .any(|worker| worker.artifact.module.is_some())
        });
        // No socket leaves out everything recording costs: the Config's
        // tracing, the router's `test` entrypoint and the receiver. An App is
        // better served unrecorded than not at all.
        let metrics = record.app.record_requests.then(|| {
            self.receivers.bind().inspect_err(|error| {
                eprintln!("organismd: {app}: this Instance's requests are not recorded: {error}");
            })
        });
        let metrics = metrics.and_then(Result::ok);
        let scripts: Vec<String> = workers
            .iter()
            .map(|worker| worker.script.to_owned())
            .collect();
        let filter = match filtered {
            true => Some(self.outbound_filter(app).await?),
            false => None,
        };
        let encoded = encode_preflighted_app_config(
            &AppConfigInput {
                workers: &workers,
                assets_root: &assets_root,
                secret_vars: &BTreeSet::new(),
            },
            &SocketBindings {
                public_name: socket_names.public.clone(),
                public_service: ROUTER_SERVICE.into(),
                operator_name: socket_names.operator.clone(),
                operator_service: workerd::config::operator::SERVICE.into(),
                router: Some(&router),
            },
            &ClusterSettings {
                bucket: bucket.clone(),
                bucket_options,
                key,
                storage_root: data_dir.clone(),
                r2_store: Some(r2_store),
                console_api,
                metrics: metrics.as_ref().map(|socket| socket.path().to_owned()),
                // Without a cgroup there is no Ceiling to stay under.
                v8_flags: self
                    .cgroup_parent
                    .as_ref()
                    .map(|_| workerd::config::heap_flags(ceiling))
                    .unwrap_or_default(),
                outbound: filter.as_ref().map(|filter| filter.socket()),
            },
            class_plan,
            secrets,
            &directives,
        )
        .map_err(Error::Invalid)?;
        let program = workerd::locate().map_err(Error::Internal)?;
        let sandbox = base
            .map(|base| {
                if let Some(filter) = &filter {
                    base.allow_filter(filter.dir())?;
                }
                base.for_workerd(
                    &program,
                    &data_dir,
                    &credentials_dir,
                    cluster.port(),
                    console_api.map(|_| app.as_str()),
                    metrics.as_ref().map(|socket| socket.directory()),
                )
            })
            .transpose()
            .map_err(Error::Internal)?;
        self.refuse_while_closing()?;
        let sockets = InstanceSockets::bind_private(
            public,
            cluster,
            (addresses.iter())
                .map(|(script, port)| {
                    let socket = workerd::config::address_socket(script);
                    (socket, SocketAddr::new(public.ip(), *port))
                })
                .collect(),
        )
        .map_err(Error::Internal)?;
        before_launch.await?;
        self.refuse_while_closing()?;
        let cgroup = self
            .cgroup_parent
            .as_ref()
            .map(|parent| {
                let name = format!("instance-{}", token::hex(&token::random::<16>()?));
                workerd::cgroup::InstanceCgroup::create(parent, &name, ceiling)
            })
            .transpose()
            .map_err(Error::Internal)?;
        // What its batches and samples are kept as.
        let source = Source {
            app: app.clone(),
            created: record.created,
            generation,
            version: encoded.version.clone(),
            workers: scripts,
        };
        // Served before workerd starts, and until the Instance is reaped.
        let metrics = metrics.map(|socket| socket.serve(source.clone()));
        let mut instance = Instance::launch_until(
            InstanceSpec {
                program,
                config: encoded.bytes,
                // Native diagnostics can quote directive text from the Config.
                confidential_config: !secrets.is_empty() || !directives.is_empty(),
                data_dir,
                bucket,
                region: region.to_owned(),
                credentials,
                ca_env: filter.is_some(),
                storage_access,
                sockets,
                socket_names,
                sandbox,
                cgroup,
                metrics,
            },
            fence,
            &self.cleanup_stop,
        )
        .await
        .context("launch workerd candidate")
        .map_err(Error::Internal)?;
        let ready = tokio::select! {
            biased;
            _ = fence.cancelled() => Err(anyhow!("organismd no longer holds the Bucket lease")),
            _ = self.cleanup_stop.cancelled() => Err(anyhow!("organismd is stopping")),
            ready = instance.wait_ready(self.roll_timeout) => ready
                .context("wait for workerd candidate readiness")
                .map_err(|error| match crate::process::open_files_hint() {
                    Some(hint) => error.context(hint),
                    None => error,
                }),
        };
        if let Err(error) = ready {
            return Err(Error::Internal(instance.discard(error).await));
        }
        // From here its figures are kept, though it may never count one.
        self.metrics.track(app, record.created);
        Ok(WorkerdCandidate {
            instance,
            port: public.port(),
            address_blocks,
            addresses,
            filter,
            ceiling_mb: ceiling,
            sampled_as: source,
            version: encoded.version,
            class_keys: encoded.class_keys,
            sqlite_class_keys,
            _reservation: reservation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::CandidateClasses;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use crate::artifact::{Artifact, assets};
    use crate::bucket::Bucket;
    use crate::config::{Config, Credentials};
    use crate::metrics::Trigger;
    use crate::metrics::receiver::Receivers;
    use crate::metrics::receiver::tests::Recorded;
    use crate::registry::{Deployed, Record, Registry};
    use crate::storage::AppCredentials;
    use crate::storage::StorageAccess;
    use crate::supervisor::{Entry, Supervisor, bindable};

    fn fixture(
        store: Option<(&str, &str, &str, Credentials)>,
    ) -> (
        tempfile::TempDir,
        Supervisor,
        Record,
        Deployed,
        Vec<Artifact>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::parse(
            r#"{"bucket":"test-candidate","endpoint":"http://127.0.0.1:1","budget":{"memoryMb":2048}}"#,
        )
        .unwrap();
        config.data_dir = dir.path().join("data");
        let credentials = if let Some((bucket, endpoint, region, credentials)) = store {
            config.bucket = bucket.into();
            config.endpoint = Some(endpoint.into());
            config.region = region.into();
            credentials
        } else {
            Credentials {
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                session_token: None,
            }
        };
        let bucket = Bucket::new(&config, &credentials).unwrap();
        let supervisor = Supervisor::new(
            StorageAccess::new(
                &config,
                Arc::new(AppCredentials::new(&config, &credentials, None).unwrap()),
            ),
            bucket.clone(),
            config.bucket,
            config.data_dir,
            config.budget,
            Registry::new(bucket.clone()),
            None,
        );
        let port = supervisor
            .new_block(&supervisor.apps.lock().unwrap(), "shop")
            .unwrap();
        let record: Record = serde_json::from_value(json!({
            "app": {"name": "shop"}, "runtime": "workerd", "created": 1,
            "generation": 0, "port": port, "layout": {"number": crate::workerd::layout()},
        }))
        .unwrap();
        let artifact = |code: &str, bindings| -> Artifact {
            serde_json::from_value(json!({
                "module": {"name": "index.js", "content": code},
                "config": {"compatibility_date": "2026-10-01",
                           "durable_objects": {"bindings": bindings}}
            }))
            .unwrap()
        };
        let mut workers = vec![
            artifact(
                "export class Counter {}\nexport default { fetch() { return new Response('counter'); } };",
                json!([
                    {"name": "FIRST", "class_name": "Counter"},
                    {"name": "SECOND", "class_name": "Counter"}
                ]),
            ),
            artifact(
                "export default { fetch(request, env) { return new Response(env.GREETING); } };",
                json!([{"name": "COUNTER", "class_name": "Counter", "script_name": "counter"}]),
            ),
        ];
        workers[1]
            .config
            .insert("assets".into(), json!({"binding": "ASSETS"}));
        let deployed = serde_json::from_value(json!({
            "defaultScript": "shop", "vars": {"GREETING": "hello"},
            "workers": [
                {"artifact": workers[0].id(), "script": "counter"},
                {"artifact": workers[1].id(), "script": "shop"}
            ],
        }))
        .unwrap();
        supervisor
            .apps
            .lock()
            .unwrap()
            .insert("shop".into(), Entry::new(record.clone()));
        (dir, supervisor, record, deployed, workers)
    }

    fn shared(artifacts: Vec<Artifact>) -> Vec<Arc<Artifact>> {
        artifacts.into_iter().map(Arc::new).collect()
    }

    #[tokio::test]
    async fn restoring_a_commit_cannot_invent_a_missing_class_key() {
        let (_dir, supervisor, mut record, deployed, artifacts) = fixture(None);
        record.deployed = Some(deployed.clone());
        let error = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                shared(artifacts),
                CandidateClasses::Restore,
                &Default::default(),
            )
            .await
            .err()
            .expect("restore cannot assign a new key");
        assert!(
            error.message().contains("recorded class keys"),
            "{}",
            error.message()
        );
        // The failed start holds no reservation. Probing the OS for the
        // ports would race any other process in the range (parallel tests,
        // outgoing connections), so check organismd's own record.
        let apps = supervisor.apps.lock().unwrap();
        assert_eq!(apps["shop"].workerd_pending_port, None);
    }

    #[tokio::test]
    #[ignore = "requires pinned workerd and an isolated S3 bucket named by ORGANISM_TEST_CANDIDATE_BUCKET"]
    async fn ordered_commit_starts_an_unpublished_candidate_with_class_keys() {
        let env = |name| std::env::var(name).unwrap_or_else(|_| panic!("missing {name}"));
        let (_dir, supervisor, record, mut deployed, mut artifacts) = fixture(Some((
            &env("ORGANISM_TEST_CANDIDATE_BUCKET"),
            &env("ORGANISM_TEST_S3_ENDPOINT"),
            &env("ORGANISM_TEST_S3_REGION"),
            Credentials {
                access_key_id: env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
                secret_access_key: env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
                session_token: None,
            },
        )));
        let asset = b"staged asset";
        let digest = crate::token::sha256_hex(asset);
        artifacts[1].assets.push(assets::Asset {
            path: "hello.txt".into(),
            sha256: digest.clone(),
            size: asset.len() as u64,
        });
        deployed.workers[1].artifact = artifacts[1].id();
        supervisor
            .bucket
            .put(&assets::key(&digest), asset.to_vec())
            .await
            .unwrap();
        let candidate = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                shared(artifacts.clone()),
                CandidateClasses::Commit,
                &Default::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.message()));
        let pid = candidate.instance.pid().unwrap();
        assert!(crate::token::is_sha256_hex(&candidate.version));
        assert_eq!(candidate.port, record.port);
        assert_eq!(
            candidate.class_keys.0,
            [(
                "7:counter:Counter".into(),
                "cells:v1:7:counter:Counter".into()
            )]
            .into()
        );
        assert!(supervisor.apps.lock().unwrap().is_empty());
        let get = |path| async move {
            let response =
                reqwest::get(format!("http://127.0.0.1:{}{path}", candidate.port)).await?;
            response.error_for_status()?.text().await
        };
        let responses = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(get("/"), get("/hello.txt"))
        })
        .await;
        candidate.instance.kill().await.unwrap();
        assert_eq!(
            responses.unwrap().unwrap(),
            ("hello".into(), "staged asset".into())
        );
        assert!(bindable(record.port) && bindable(record.port + 1));
        // SAFETY: signal zero only checks whether the just-reaped PID exists.
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );

        deployed.workers.push(
            serde_json::from_value(json!({"artifact": artifacts[1].id(), "router": true})).unwrap(),
        );
        let refused = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                shared(artifacts),
                CandidateClasses::Commit,
                &Default::default(),
            )
            .await
            .err()
            .expect("workerd refuses a staged router");
        assert!(refused.message().contains("remove the router Artifact"));
    }

    #[tokio::test]
    #[ignore = "requires the pinned workerd executable on PATH"]
    async fn failed_workerd_candidate_releases_its_slot() {
        let (_dir, supervisor, record, deployed, artifacts) = fixture(None);
        let error = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                shared(artifacts),
                CandidateClasses::Commit,
                &Default::default(),
            )
            .await
            .err()
            .expect("an unreachable bucket cannot become ready");
        assert!(
            error.message().contains("could not load deployments"),
            "{}",
            error.message()
        );
        assert!(bindable(record.port) && bindable(record.port + 1));
        assert!(supervisor.apps.lock().unwrap().is_empty());
    }

    /// A bucket of the test store, made as the integration harness makes one.
    fn create_bucket(name: &str) {
        let weed = std::env::var("ORGANISM_TEST_WEED").unwrap_or_else(|_| "weed".into());
        let master = std::env::var("ORGANISM_TEST_STORE_MASTER").expect("missing store master");
        let mut shell = std::process::Command::new(weed)
            .args(["shell", &format!("-master={master}")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("run weed shell");
        std::io::Write::write_all(
            &mut shell.stdin.take().unwrap(),
            format!("s3.bucket.create -name {name}\n").as_bytes(),
        )
        .unwrap();
        assert!(shell.wait().unwrap().success());
    }

    const RECORDED_API: &str = r#"
import { WorkerEntrypoint } from "cloudflare:workers";
export default class extends WorkerEntrypoint {
  async fetch() { return new Response("api"); }
  add(a, b) { return a + b; }
}
"#;

    const RECORDED_SHOP: &str = r#"
import { DurableObject } from "cloudflare:workers";
export class Room extends DurableObject {
  async fetch() {
    await this.ctx.storage.setAlarm(Date.now() + 100);
    return new Response("set");
  }
  async alarm() {}
}
export default {
  async fetch(request, env) {
    switch (new URL(request.url).pathname) {
      case "/service": return env.API.fetch(request);
      case "/rpc": return new Response(String(await env.API.add(1, 2)));
      case "/queue": await env.JOBS.send("job"); return new Response("sent");
      case "/alarm": return env.ROOM.getByName("a").fetch(request);
      case "/broken": return new Response("broken", { status: 503 });
      case "/throw": throw new Error("thrown");
      default: return new Response("plain");
    }
  },
  async queue(batch) { batch.ackAll(); },
  async scheduled() {},
};
"#;

    /// A real Instance, started as the lifecycle starts one, and every way an
    /// invocation comes about, through to what the receiver records.
    #[tokio::test]
    async fn every_trigger_of_a_real_instance_is_recorded() {
        let Ok(endpoint) = std::env::var("ORGANISM_TEST_S3_ENDPOINT") else {
            eprintln!("SKIPPED every_trigger_of_a_real_instance_is_recorded: no test store");
            return;
        };
        let env = |name| std::env::var(name).unwrap_or_else(|_| panic!("missing {name}"));
        let bucket = format!("organism-metrics-test-{}", std::process::id());
        create_bucket(&bucket);
        let (_dir, mut supervisor, record, _, _) = fixture(Some((
            &bucket,
            &endpoint,
            &env("ORGANISM_TEST_S3_REGION"),
            Credentials {
                access_key_id: env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
                secret_access_key: env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
                session_token: None,
            },
        )));
        let recorded = Arc::new(Recorded::default());
        supervisor.receivers = Receivers::new(recorded.clone());

        let artifact = |code: &str, config: serde_json::Value| -> Artifact {
            let mut artifact: Artifact = serde_json::from_value(json!({
                "module": {"name": "index.js", "content": code},
                "config": config,
            }))
            .unwrap();
            artifact
                .config
                .insert("compatibility_date".into(), json!("2026-09-01"));
            artifact
        };
        let mut artifacts = vec![
            artifact(RECORDED_API, json!({})),
            artifact(
                RECORDED_SHOP,
                json!({
                    "services": [{"binding": "API", "service": "api"}],
                    "durable_objects": {"bindings": [{"name": "ROOM", "class_name": "Room"}]},
                    "migrations": [{"tag": "v1", "new_sqlite_classes": ["Room"]}],
                    "queues": {
                        "producers": [{"binding": "JOBS", "queue": "jobs"}],
                        "consumers": [{"queue": "jobs", "max_batch_timeout": 0}],
                    },
                    "triggers": {"crons": ["* * * * *"]},
                }),
            ),
        ];
        // With assets, a request reaches the Worker by way of the assets
        // service, which must not give it a parent span either.
        let asset = b"staged asset";
        let digest = crate::token::sha256_hex(asset);
        artifacts[1]
            .config
            .insert("assets".into(), json!({"binding": "ASSETS"}));
        artifacts[1].assets.push(assets::Asset {
            path: "hello.txt".into(),
            sha256: digest.clone(),
            size: asset.len() as u64,
        });
        supervisor
            .bucket
            .put(&assets::key(&digest), asset.to_vec())
            .await
            .unwrap();
        let deployed = serde_json::from_value(json!({
            "defaultScript": "shop",
            "workers": [
                {"artifact": artifacts[0].id(), "script": "api"},
                {"artifact": artifacts[1].id(), "script": "shop"},
            ],
        }))
        .unwrap();
        let candidate = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                shared(artifacts),
                CandidateClasses::Commit,
                &Default::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.message()));

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let get = |path: &'static str| {
            let request = http.get(format!("http://127.0.0.1:{}{path}", candidate.port));
            async move { request.send().await.unwrap().status().as_u16() }
        };
        // An asset is served without the Worker, so nothing is counted for it.
        for (path, status) in [
            ("/hello.txt", 200),
            ("/", 200),
            ("/service", 200),
            ("/rpc", 200),
            ("/queue", 200),
            ("/alarm", 200),
            ("/broken", 503),
            ("/throw", 500),
        ] {
            assert_eq!(get(path).await, status, "{path}");
        }

        // (Worker, trigger, status, ok) and how many; `api` is 0, `shop` 1.
        let counted = || {
            let mut counted = BTreeMap::new();
            for one in recorded.invocations.lock().unwrap().iter() {
                let key = (one.worker, one.trigger, one.status, one.ok);
                *counted.entry(key).or_insert(0) += 1;
            }
            counted
        };
        let cron = (1, Trigger::Cron, None, true);
        // The cron run comes on the minute; the queue, the alarm and the last
        // batches in their own time.
        let _ = tokio::time::timeout(Duration::from_secs(90), async {
            while !counted().contains_key(&cron) || recorded.invocations.lock().unwrap().len() < 13
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await;
        let mut counted = counted();
        assert!(counted.remove(&cron).is_some(), "no cron run: {counted:?}");
        assert_eq!(
            counted,
            BTreeMap::from([
                // From outside: `/`, `/service`, `/rpc`, `/queue` and `/alarm`.
                ((1, Trigger::Http, Some(200), true), 5),
                ((1, Trigger::Http, Some(503), true), 1),
                ((1, Trigger::Http, None, false), 1),
                // The service binding's fetch and RPC, and the object's fetch.
                ((0, Trigger::Service, Some(200), true), 1),
                ((0, Trigger::Service, None, true), 1),
                ((1, Trigger::Service, Some(200), true), 1),
                ((1, Trigger::Queue, None, true), 1),
                // The alarm.
                ((1, Trigger::Other, None, true), 1),
            ])
        );
        assert_eq!(recorded.drops(), 0);
        assert_eq!(
            *recorded.versions.lock().unwrap(),
            [candidate.version.clone()].into()
        );

        // A receiver that is gone, and then one that never answers, cost the
        // App nothing.
        let socket = candidate.instance.metrics_socket().unwrap().to_owned();
        std::fs::remove_file(&socket).unwrap();
        for _ in 0..20 {
            assert_eq!(get("/").await, 200);
        }
        let _stalled = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for _ in 0..50 {
            assert_eq!(get("/").await, 200);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        candidate.instance.kill().await.unwrap();
    }
}
