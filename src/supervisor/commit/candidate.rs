//! Preparing a workerd Instance without publishing it.

use std::collections::BTreeSet;
use std::fs;
use std::net::SocketAddr;

use anyhow::{Context, anyhow};

use super::{Error, Supervisor, served_script, with_vars, worker_scripts};
use crate::app_config::ClassKeys;
use crate::artifact::{Artifact, assets};
use crate::registry::{Deployed, Record, Runtime};
use crate::secrets::commit_sets::SecretBindings;
use crate::supervisor::{Placement, check_incarnation, not_found, remove_dir};
use crate::workerd::config::{
    AppConfigInput, ClassPlan, ClusterSettings, R2Store, SocketBindings, WorkerInput,
    encode_preflighted_app_config, restore_class_plan,
};
use crate::workerd::launcher::{
    CredentialsFile, Instance, InstanceSockets, InstanceSpec, SocketNames,
};
use crate::{token, workerd};

pub(in crate::supervisor) enum CandidateClasses {
    #[cfg(test)]
    Commit,
    Restore,
    Roll {
        plan: ClassPlan,
        same_block: bool,
    },
}

pub(in crate::supervisor) struct WorkerdCandidate<'a> {
    pub(in crate::supervisor) instance: Instance,
    pub(in crate::supervisor) port: u16,
    pub(in crate::supervisor) version: String,
    pub(in crate::supervisor) class_keys: ClassKeys,
    pub(in crate::supervisor) sqlite_class_keys: BTreeSet<String>,
    // Held until the caller publishes the slot or kills and reaps the child.
    _reservation: PortReservation<'a>,
}

struct PortReservation<'a> {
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
        }
    }
}

impl Supervisor {
    async fn reserve_workerd_slot(
        &self,
        record: &Record,
        same_block: bool,
    ) -> Result<(SocketAddr, SocketAddr, String, PortReservation<'_>), Error> {
        // A CREATE holds `app_settings` from slot selection until its Entry is
        // visible. Only the slot selection/reservation, not child I/O, needs
        // to wait on that lock; other allocations then see the pending slot.
        let _settings = tokio::select! {
            biased;
            _ = self.cleanup_stop.cancelled() => return Err(Error::Conflict("organismd is stopping".into())),
            _ = self.bucket.fence().cancelled() => return Err(Error::Conflict("organismd no longer holds the Bucket lease".into())),
            settings = self.app_settings.lock() => settings,
        };
        let mut apps = self.apps.lock().unwrap();
        self.refuse_while_closing()?;
        let app = &record.app.name;
        let entry = crate::supervisor::live_in(&apps, app)?;
        check_incarnation(app, record.created, entry.created)?;
        let placement = if same_block {
            Placement::Stay(record.port)
        } else {
            Placement::Keep(record.port)
        };
        let (public, cluster) = self
            .node_ports(&apps, app, record.generation, placement)
            .map_err(Error::Internal)?;
        let entry = apps.get_mut(app).ok_or_else(|| not_found(app))?;
        if entry.workerd_peer_key.is_none() {
            entry.workerd_peer_key =
                Some(token::hex(&token::random::<32>().map_err(Error::Internal)?));
        }
        entry.workerd_pending_port = Some(public.port());
        Ok((
            public,
            cluster,
            entry
                .workerd_peer_key
                .clone()
                .expect("cluster key initialized"),
            PortReservation {
                supervisor: self,
                app: app.clone(),
                created: record.created,
            },
        ))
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
        artifacts: Vec<Artifact>,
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
        artifacts: Vec<Artifact>,
        classes: CandidateClasses,
        secrets: &SecretBindings,
        before_launch: impl Future<Output = Result<(), Error>>,
    ) -> Result<WorkerdCandidate<'_>, Error> {
        if record.runtime != Some(Runtime::Workerd) {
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
        let scripts = worker_scripts(app, deployed)?;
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
            if !artifact.d1_migrations.is_empty() {
                return Err(Error::Invalid(format!(
                    "Worker {script}: workerd does not yet apply D1 migrations"
                )));
            }
        }
        let mut artifacts = with_vars(artifacts, &deployed.vars)?;
        for (script, artifact) in scripts.iter().zip(&mut artifacts) {
            crate::artifact::d1::normalize_workerd_bindings(&mut artifact.config)
                .map_err(|error| Error::Invalid(format!("Worker {script}: {error}")))?;
        }
        let workers: Vec<_> = scripts
            .into_iter()
            .zip(&artifacts)
            .map(|(script, artifact)| WorkerInput { script, artifact })
            .collect();
        let same_block = matches!(
            &classes,
            CandidateClasses::Roll {
                same_block: true,
                ..
            }
        );
        let mut class_plan = match classes {
            #[cfg(test)]
            CandidateClasses::Commit => {
                crate::workerd::config::preflight_class_update(&workers, &record.class_keys)
            }
            CandidateClasses::Restore => restore_class_plan(&workers, &record.class_keys),
            CandidateClasses::Roll { plan, .. } => Ok(plan),
        }
        .map_err(Error::Invalid)?;
        class_plan.retain_sqlite(&record.sqlite_class_keys);
        let mut sqlite_class_keys = record.sqlite_class_keys.clone();
        sqlite_class_keys.extend(class_plan.sqlite_keys().cloned());
        let target = served_script(app, deployed);
        let ingress = workers
            .iter()
            .find(|worker| worker.script == target)
            .context("Commit has no ingress Worker")
            .map_err(Error::Internal)?;
        let target = if !deployed.workers.last().is_some_and(|worker| worker.router)
            && ingress.artifact.config.contains_key("assets")
        {
            format!("{target}-assets")
        } else {
            target.to_owned()
        };

        let generation = record.generation;
        let (public, cluster, key, reservation) =
            self.reserve_workerd_slot(record, same_block).await?;
        let data_dir = self.node_dir(app, generation);
        fs::create_dir_all(&data_dir).map_err(|error| Error::Internal(error.into()))?;
        let data_dir = data_dir
            .canonicalize()
            .map_err(|error| Error::Internal(error.into()))?;
        let assets_root = data_dir.join("assets");
        let fence = self.bucket.fence();
        let base = crate::lease::guard(fence, self.node_base(app, record.created))
            .await
            .map_err(Error::Internal)?;
        let app_credentials = self.app_credentials(app).map_err(Error::Internal)?;
        let credentials = CredentialsFile::new(
            &data_dir,
            &app_credentials.access_key_id,
            &app_credentials.secret_access_key,
            app_credentials.session_token.as_deref(),
        )
        .map_err(Error::Internal)?;
        let (endpoint, region) = self.celld.storage_location();
        let fleet = self.fleet_bucket(app);
        let bucket = format!("s3://{fleet}");
        let (store_bucket, _) = fleet.split_once('/').expect("Fleet has an App Prefix");
        let r2_store = R2Store {
            endpoint: endpoint.map(str::to_owned),
            bucket: store_bucket.to_owned(),
            prefix: app.clone(),
            region: region.to_owned(),
            credentials: app_credentials,
        };
        let mut bucket_options = vec![
            format!("aws_region={region}"),
            format!("aws_credentials_file={}", credentials.path().display()),
        ];
        if let Some(endpoint) = endpoint {
            bucket_options.push(format!("aws_endpoint={endpoint}"));
        }
        let socket_names = SocketNames {
            public: "public".into(),
            operator: "operator".into(),
        };
        let encoded = encode_preflighted_app_config(
            &AppConfigInput {
                workers: &workers,
                assets_root: &assets_root,
                secret_vars: &BTreeSet::new(),
            },
            &SocketBindings {
                public_name: socket_names.public.clone(),
                public_service: target.clone(),
                operator_name: socket_names.operator.clone(),
                operator_service: target,
            },
            &ClusterSettings {
                bucket: bucket.clone(),
                bucket_options,
                key,
                storage_root: data_dir.clone(),
                r2_store: Some(r2_store),
            },
            class_plan,
            secrets,
        )
        .map_err(Error::Invalid)?;

        crate::lease::guard(fence, async {
            // An unpublished attempt may have staged different files in the same slot.
            remove_dir(&assets_root)?;
            for worker in workers
                .iter()
                .filter(|worker| worker.artifact.config.contains_key("assets"))
            {
                let dir = assets_root.join(worker.script);
                fs::create_dir_all(dir.join(assets::DIRECTORY))?;
                self.write_assets(worker.artifact, &dir).await?;
            }
            workerd::config::prepare_storage_dirs(&data_dir)
                .context("prepare workerd storage directories")
        })
        .await
        .map_err(Error::Internal)?;
        let program = workerd::locate().map_err(Error::Internal)?;
        let sandbox = base
            .map(|base| base.for_workerd(&program, &data_dir, cluster.port()))
            .transpose()
            .map_err(Error::Internal)?;
        self.refuse_while_closing()?;
        let sockets = InstanceSockets::bind_private(public, cluster).map_err(Error::Internal)?;
        before_launch.await?;
        self.refuse_while_closing()?;
        let mut instance = Instance::launch_until(
            InstanceSpec {
                program,
                config: encoded.bytes,
                confidential_config: !secrets.is_empty(),
                data_dir,
                bucket,
                region: region.to_owned(),
                credentials,
                sockets,
                socket_names,
                sandbox,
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
            ready = instance.wait_ready(self.roll_timeout) => ready.context("wait for workerd candidate readiness"),
        };
        if let Err(error) = ready {
            return Err(Error::Internal(instance.discard(error).await));
        }
        Ok(WorkerdCandidate {
            instance,
            port: public.port(),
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
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;

    use crate::artifact::{Artifact, assets};
    use crate::bucket::Bucket;
    use crate::celld::Celld;
    use crate::config::{Config, Credentials};
    use crate::registry::{Deployed, Record, Registry};
    use crate::storage::AppCredentials;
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
            r#"{"bucket":"test-candidate","endpoint":"http://127.0.0.1:1","celld":{"version":"test"},"budget":{"memoryMb":2048,"placementWeight":64}}"#,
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
            Celld::new(
                &config,
                PathBuf::from("celld"),
                Arc::new(AppCredentials::new(&config, &credentials, None).unwrap()),
            )
            .unwrap(),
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
            "generation": 0, "port": port,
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

    #[tokio::test]
    async fn restoring_a_commit_cannot_invent_a_missing_class_key() {
        let (_dir, supervisor, mut record, deployed, artifacts) = fixture(None);
        record.deployed = Some(deployed.clone());
        let error = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                artifacts,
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
        assert!(bindable(record.port) && bindable(record.port + 1));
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
                artifacts.clone(),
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

        let mut router = artifacts[1].clone();
        router.module.as_mut().unwrap().content =
            "export default { fetch() { return new Response('router'); } };".into();
        deployed.workers.push(
            serde_json::from_value(json!({"artifact": router.id(), "router": true})).unwrap(),
        );
        artifacts.push(router);
        let routed = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                artifacts,
                CandidateClasses::Commit,
                &Default::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.message()));
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            reqwest::get(format!("http://127.0.0.1:{}/hello.txt", routed.port))
                .await?
                .error_for_status()?
                .text()
                .await
        })
        .await;
        routed.instance.kill().await.unwrap();
        assert_eq!(response.unwrap().unwrap(), "router");
    }

    #[tokio::test]
    #[ignore = "requires the pinned workerd executable on PATH"]
    async fn failed_workerd_candidate_releases_its_slot() {
        let (_dir, supervisor, record, deployed, artifacts) = fixture(None);
        let error = supervisor
            .start_workerd_candidate(
                &record,
                &deployed,
                artifacts,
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
}
