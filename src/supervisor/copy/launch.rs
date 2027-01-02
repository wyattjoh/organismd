//! Starts the Instance that reads an App's stored objects in its place.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context as _, anyhow};
use tokio::sync::watch;

use super::super::workerd_instance::{InstancePorts, WorkerdInstance};
use super::super::{Error, Supervisor, address_ports};
use super::class::Class;
use crate::metrics::Source;
use crate::registry::{Deployed, Record};
use crate::state::Authority;
use crate::workerd::config::copier::{CopierInput, encode_copier_config};
use crate::workerd::config::{self, ClusterSettings, address_socket};
use crate::workerd::launcher::{
    CredentialsFile, Instance, InstanceSockets, InstanceSpec, SocketNames, Unreaped,
};
use crate::{lease, token, workerd};

/// Why no copier came up.
pub(super) enum NotStarted {
    Failed(Error),
    /// The same, but its process may still run.
    Unconfirmed(anyhow::Error),
}

impl From<Error> for NotStarted {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<anyhow::Error> for NotStarted {
    fn from(error: anyhow::Error) -> Self {
        match error.is::<Unreaped>() {
            true => Self::Unconfirmed(error),
            false => Self::Failed(Error::Internal(error)),
        }
    }
}

impl Supervisor {
    /// Starts a copier for `class` in the slot and generation of the App of
    /// `record`, which `previous`, its last Instance, has left: the caller
    /// saw it reaped. Without one, this organismd has started none. An App
    /// whose ports can't be used any more moves first, as at any start. The
    /// copier may reach the store's port and no other, whether or not the App
    /// has an Outbound filter, and its requests aren't recorded.
    /// Only one that `writes` has the code to change an object.
    /// Await it to completion, with the App's Roll lock held.
    pub(super) async fn launch_copier(
        self: &Arc<Self>,
        record: &Record,
        deployed: &Deployed,
        class: &Class,
        previous: Option<&WorkerdInstance>,
        writes: bool,
        tracked: watch::Receiver<()>,
    ) -> Result<Arc<WorkerdInstance>, NotStarted> {
        if previous.is_none() {
            self.settle_credentials(&record.app.name, record.created)
                .await;
        }
        // A copier before this one may have moved the App.
        let (record, _) = self.copy_records(&record.app.name, record.created)?;
        let (app, generation) = (&record.app.name, record.generation);
        // As the App's own Instance, which Serve's ports lead to.
        let scripts: Vec<&str> = match !record.address_blocks.is_empty() || record.machine.is_some()
        {
            true => deployed.addresses().collect(),
            false => Vec::new(),
        };
        // The reservation may end once this returns: the slot is the one the
        // App's entry holds by then.
        let slot = self.reserve_copier_slot(&record, &scripts).await?;
        self.record_move(&record, slot.public.port(), &slot.address_blocks)
            .await?;
        let addresses: Vec<(String, u16)> = (scripts.iter())
            .map(|script| script.to_string())
            .zip(address_ports(&slot.address_blocks, generation))
            .collect();
        // The App's Instance could write anywhere in it, symlinks included.
        self.remove_generation(app, generation)?;
        let data_dir = self.instance_dir(app, generation);
        std::fs::create_dir_all(&data_dir).context("create the copier's data directory")?;
        let data_dir = (data_dir.canonicalize()).context("resolve the copier's data directory")?;
        config::prepare_storage_dirs(&data_dir).context("prepare workerd storage directories")?;
        let fence = self.bucket.fence();
        let base = lease::guard(fence, self.instance_base(app, record.created, true)).await?;
        let app_credentials = self.app_credentials(app)?;
        let credentials_dir = self.credentials_dir(app, generation);
        let credentials_dir = std::fs::create_dir_all(&credentials_dir)
            .and_then(|()| credentials_dir.canonicalize())
            .context("create the copier's credentials directory")?;
        let credentials = CredentialsFile::new(
            &credentials_dir,
            &app_credentials.access_key_id,
            &app_credentials.secret_access_key,
            app_credentials.session_token.as_deref(),
        )?;
        let (endpoint, region) = self.storage.storage_location();
        let bucket = format!("s3://{}", self.fleet_bucket(app));
        let mut bucket_options = vec![
            format!("aws_region={region}"),
            format!("aws_credentials_file={}", credentials.path().display()),
        ];
        if let Some(endpoint) = endpoint {
            bucket_options.push(format!("aws_endpoint={endpoint}"));
        }
        let flags: Vec<&str> = (class.compatibility_flags.iter())
            .map(String::as_str)
            .collect();
        let encoded = encode_copier_config(
            &CopierInput {
                unique_key: &class.unique_key,
                sqlite: class.sqlite,
                compatibility_date: &class.compatibility_date,
                compatibility_flags: &flags,
                addresses: &scripts,
                writes,
            },
            &ClusterSettings {
                bucket: bucket.clone(),
                bucket_options,
                key: slot.key,
                storage_root: data_dir.clone(),
                r2_store: None,
                console_api: None,
                metrics: None,
                // Without a cgroup there is no Ceiling to stay under.
                v8_flags: self
                    .cgroup_parent
                    .as_ref()
                    .map(|_| config::heap_flags(slot.ceiling))
                    .unwrap_or_default(),
                outbound: None,
            },
        )
        .map_err(Error::Invalid)?;
        let program = workerd::locate()?;
        let sandbox = base
            .map(|base| {
                let port = slot.cluster.port();
                base.for_workerd(&program, &data_dir, &credentials_dir, port, None, None)
            })
            .transpose()?;
        let sockets = InstanceSockets::bind_private(
            slot.public,
            slot.cluster,
            (addresses.iter())
                .map(|(script, port)| {
                    let address = SocketAddr::new(slot.public.ip(), *port);
                    (address_socket(script), address)
                })
                .collect(),
        )?;
        let cgroup = self
            .cgroup_parent
            .as_ref()
            .map(|parent| {
                let name = format!("instance-{}", token::hex(&token::random::<16>()?));
                workerd::cgroup::InstanceCgroup::create(parent, &name, slot.ceiling)
            })
            .transpose()?;
        let source = Source {
            app: app.clone(),
            created: record.created,
            generation,
            version: encoded.version,
            workers: Vec::new(),
        };
        self.refuse_while_closing()?;
        let mut instance = Instance::launch_until(
            InstanceSpec {
                program,
                config: encoded.bytes,
                confidential_config: false,
                data_dir,
                bucket,
                region: region.to_owned(),
                credentials,
                // It has no Outbound filter, so no TLS of workerd's own either.
                ca_env: false,
                // Straight to the store: the App's own Instances are gone, and
                // the store has to tell the next organismd of its lease.
                storage_access: None,
                sockets,
                socket_names: SocketNames {
                    public: "public".into(),
                    operator: "operator".into(),
                },
                sandbox,
                cgroup,
                metrics: None,
            },
            fence,
            &self.cleanup_stop,
        )
        .await?;
        let ready = tokio::select! {
            biased;
            _ = fence.cancelled() => Err(anyhow!("organismd no longer holds the Bucket lease")),
            _ = self.cleanup_stop.cancelled() => Err(anyhow!("organismd is stopping")),
            ready = instance.wait_ready(self.roll_timeout) => ready,
        };
        if let Err(error) = ready {
            return Err(instance.discard(error).await.into());
        }
        self.metrics.track(app, record.created);
        let ports = InstancePorts {
            public: slot.public.port(),
            addresses,
        };
        let copier = self.own_workerd(instance, ports, slot.ceiling, source, 0, tracked);
        // It is never published, and has to hand the objects back all the same.
        copier.require_handoff();
        if let Some(previous) = previous {
            copier.inherit_leases(previous);
        }
        Ok(Arc::new(copier))
    }

    /// Records the blocks that the App of `record` moves to, if it does, for
    /// its own start after the copy. The caller holds their reservation.
    async fn record_move(
        &self,
        record: &Record,
        port: u16,
        address_blocks: &[u16],
    ) -> Result<(), Error> {
        if port == record.port && address_blocks == record.address_blocks {
            return Ok(());
        }
        let moved = Record {
            port,
            address_blocks: address_blocks.to_vec(),
            ..record.clone()
        };
        self.write_record(&moved, &Authority::default(), record.clone())
            .await?;
        let app = &record.app.name;
        self.copied_entry(app, record.created, |entry| {
            entry.port = port;
            entry.address_blocks = moved.address_blocks;
        })?;
        println!(
            "organismd: App {app} moved to public port {port} and address blocks {address_blocks:?} for its copy, since one of {} and {:?} was taken",
            record.port, record.address_blocks
        );
        self.changed.notify_one();
        self.publish_services();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_may_still_run_is_told_apart() {
        let failed = || anyhow!("write encoded Config to workerd stdin");
        assert!(matches!(failed().into(), NotStarted::Failed(_)));
        // As `Instance::discard` and its callers wrap it.
        let error = failed().context(Unreaped).context("could not discard");
        assert!(matches!(error.into(), NotStarted::Unconfirmed(_)));
    }
}
