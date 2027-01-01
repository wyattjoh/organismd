//! Restore a committed workerd App from its Registry inputs, on boot or after exit.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use super::{CommitOrigin, Deletion, Error, LoadedArtifacts, Supervisor, check_incarnation};
use crate::registry::Record;
use crate::state::Authority;
use crate::supervisor::Backoff;
use crate::supervisor::workerd_instance::{InstancePorts, WorkerdInstance};

impl Supervisor {
    pub(in crate::supervisor) async fn restore_workerd(
        self: &Arc<Self>,
        name: String,
        created: u64,
    ) {
        let supervisor = self.clone();
        // The boot caller races the Bucket fence. Never drop a start in the
        // middle of launching a child or settling its Registry write.
        tokio::spawn(async move {
            let instance = supervisor
                .try_restore_workerd(&name, created, 0, None)
                .await;
            if instance.is_some() {
                println!("organismd: restored App {name}");
            }
            supervisor.supervise_workerd(name, created, instance);
        })
        .await
        .expect("workerd restore task panicked");
    }

    /// One loop per committed App. A ready Instance is reaped by its owner;
    /// retries reload the committed inputs rather than reusing the child Config.
    pub(in crate::supervisor) fn supervise_workerd(
        self: &Arc<Self>,
        name: String,
        created: u64,
        mut instance: Option<Arc<WorkerdInstance>>,
    ) {
        let closing = self.cleanup_stop.clone();
        let fence = self.bucket.fence().clone();
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut backoff = Backoff::default();
            loop {
                let (uptime, restarts) = if let Some(instance) = &instance {
                    tokio::select! {
                        _ = closing.cancelled() => return,
                        _ = fence.cancelled() => return,
                        _ = instance.retired.cancelled() => return,
                        _ = instance.exited() => {},
                    }
                    (instance.uptime(), instance.restarts.saturating_add(1))
                } else {
                    (Duration::ZERO, 0)
                };
                let mut delay = backoff.delay(uptime);
                loop {
                    if let Some(instance) = &instance {
                        instance.backing_off(delay);
                        if let Some(supervisor) = weak.upgrade() {
                            supervisor.changed.notify_one();
                        }
                    }
                    tokio::select! {
                        _ = closing.cancelled() => return,
                        _ = fence.cancelled() => return,
                        _ = tokio::time::sleep(delay) => {},
                    }
                    let Some(supervisor) = weak.upgrade() else {
                        return;
                    };
                    if instance
                        .as_ref()
                        .is_some_and(|instance| instance.retired.is_cancelled())
                        || supervisor.workerd_restore_lock(&name, created).is_none()
                    {
                        return;
                    }
                    // Do not let cancellation drop an admitted candidate.
                    if let Some(replacement) = supervisor
                        .try_restore_workerd(&name, created, restarts, instance.as_deref())
                        .await
                    {
                        println!("organismd: restarted App {name}");
                        instance = Some(replacement);
                        break;
                    }
                    delay = backoff.delay(Duration::ZERO);
                }
            }
        });
    }

    pub(in crate::supervisor) fn workerd_restore_lock(
        &self,
        name: &str,
        created: u64,
    ) -> Option<Arc<Mutex<()>>> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name)?;
        (self.refuse_while_closing().is_ok()
            && !self.bucket.fence().is_cancelled()
            && entry.created == created
            && entry.is_workerd()
            && entry.refusal().is_none()
            && entry.copying.is_none()
            && entry.deployed.is_some()
            // An Active DELETE can be refused; serialize with it rather
            // than leaving its still-live App permanently down.
            && matches!(entry.deletion, Deletion::Live | Deletion::Active)
            && !entry.workerd.as_ref().is_some_and(|instance| instance.running()))
        .then(|| entry.roll_lock.clone())
    }

    /// Readies the storage credentials that an earlier organismd left the App,
    /// before the first Instance that this one starts for it reads them. A
    /// shared-to-prefix switch whose new credentials fail keeps the App on
    /// organismd's own; a rotation a stopped organismd left half done is
    /// finished or undone. The caller holds the App's Roll lock.
    pub(in crate::supervisor) async fn settle_credentials(&self, name: &str, created: u64) {
        let credentials = self.storage.credentials();
        // Settle first: migrate would issue yet another key beside a pending
        // rotation's.
        if let Err(error) = credentials.settle(name, created).await {
            eprintln!("organismd: could not settle App {name}'s storage rotation: {error:#}");
        }
        if let Some(error) = credentials.migrate(name, created).await {
            eprintln!(
                "organismd: App {name} stays on organismd's own storage credentials: {error:#}"
            );
        }
    }

    async fn try_restore_workerd(
        self: &Arc<Self>,
        name: &str,
        created: u64,
        restarts: u32,
        previous: Option<&WorkerdInstance>,
    ) -> Option<Arc<WorkerdInstance>> {
        let lock = self.workerd_restore_lock(name, created)?;
        let _committing = tokio::select! {
            biased;
            _ = self.cleanup_stop.cancelled() => return None,
            _ = self.bucket.fence().cancelled() => return None,
            lock = lock.lock() => lock,
        };
        if previous.is_some_and(|instance| instance.retired.is_cancelled())
            || self.workerd_restore_lock(name, created).is_none()
        {
            return None;
        }
        self.settle_credentials(name, created).await;
        match self
            .start_committed_workerd(name, created, restarts, previous)
            .await
        {
            Ok(instance) => Some(instance),
            Err(error) => {
                let message = error.message();
                let _ = self.live_entry(name, |entry| {
                    if entry.created == created
                        && self.refuse_while_closing().is_ok()
                        && !self.bucket.fence().is_cancelled()
                    {
                        eprintln!("organismd: could not restore workerd App {name}: {message}");
                        entry.start_error = Some(message);
                        self.changed.notify_one();
                    }
                });
                None
            }
        }
    }

    pub(in crate::supervisor) async fn start_committed_workerd(
        self: &Arc<Self>,
        name: &str,
        created: u64,
        restarts: u32,
        previous: Option<&WorkerdInstance>,
    ) -> Result<Arc<WorkerdInstance>, Error> {
        let (fallback, tracked) = self.live_entry(name, |entry| {
            self.refuse_while_closing()?;
            check_incarnation(name, created, entry.created)?;
            Ok((entry.record(), self.workerd_tasks.subscribe()))
        })??;
        let deployed = fallback
            .deployed
            .as_ref()
            .ok_or_else(|| Error::Conflict(format!("App {name} has no recorded Commit")))?;
        // A no-op restore must not publish against an uncertain record left
        // by a previous failed write, either.
        self.finish_repair(name).await?;
        // The settled record names the one generation to keep.
        if let Err(error) = self.remove_other_generations(name, fallback.generation) {
            eprintln!(
                "organismd: could not remove what App {name}'s other generations left: {error:#}"
            );
        }
        let mut loaded = LoadedArtifacts::new();
        let artifacts = tokio::select! {
            biased;
            _ = self.cleanup_stop.cancelled() => return Err(Error::Conflict("organismd is stopping".into())),
            _ = self.bucket.fence().cancelled() => return Err(Error::Conflict("organismd no longer holds the Bucket lease".into())),
            artifacts = self.load_workerd_workers(name, deployed, CommitOrigin::Recorded, &mut loaded) => artifacts?,
        };
        // An Artifact still shared is copied when it is next changed
        // (`change_shared`), so let go of these references.
        drop(loaded);
        let secrets = self.load_workerd_secrets(&fallback).await?;
        let candidate = self
            .start_workerd_candidate(
                &fallback,
                deployed,
                artifacts,
                super::candidate::CandidateClasses::Restore,
                &secrets,
            )
            .await?;
        let instance = self.own_workerd(
            candidate.instance,
            InstancePorts {
                public: candidate.port,
                addresses: candidate.addresses,
            },
            candidate.ceiling_mb,
            candidate.sampled_as,
            restarts,
            tracked.clone(),
        );
        let instance = Arc::new(instance.with_filter(candidate.filter));
        if let Some(previous) = previous {
            instance.inherit_leases(previous);
        }
        let record = Record {
            port: candidate.port,
            address_blocks: candidate.address_blocks,
            version: Some(candidate.version),
            sqlite_class_keys: candidate.sqlite_class_keys,
            ..fallback.clone()
        };
        let settled = async {
            self.live_entry(name, |_| self.refuse_while_closing())??;
            if !instance.running() {
                return Err(Error::Conflict(format!("App {name}'s workerd candidate exited during restore")));
            }
            if record.version != fallback.version {
                eprintln!(
                    "organismd: App {name}'s recorded Version {} differs from regenerated Version {}",
                    fallback.version.as_deref().unwrap_or("<missing>"),
                    record.version.as_deref().expect("regenerated Version"),
                );
            }
            if record.version != fallback.version || record.port != fallback.port || record.address_blocks != fallback.address_blocks || record.sqlite_class_keys != fallback.sqlite_class_keys {
                self.write_record_while(&record, &Authority::default(), fallback.clone(), async {
                    instance.exited().await;
                    Error::Conflict(format!("App {name}'s workerd candidate exited during restore"))
                }).await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = settled {
            instance.stop().await;
            return Err(error);
        }
        let installed = {
            let mut apps = self.apps.lock().unwrap();
            // DELETE can mark Active while a CAS is in flight. It reads the
            // acknowledged fields after this lock holder reaps the child.
            let entry = apps.get_mut(name).expect("Commit lock holds the App");
            entry.port = record.port;
            entry.address_blocks.clone_from(&record.address_blocks);
            entry.version = record.version;
            entry.sqlite_class_keys = record.sqlite_class_keys;
            self.install_workerd(entry, &instance)
        };
        self.changed.notify_one();
        if !installed {
            instance.stop().await;
            return Err(Error::Conflict(format!(
                "App {name}'s restored Instance could not be published"
            )));
        }
        if record.port != fallback.port {
            println!(
                "organismd: App {name} restored on public port {}, since {} was taken",
                record.port, fallback.port
            );
        }
        if record.address_blocks != fallback.address_blocks {
            println!(
                "organismd: App {name} restored on address blocks {:?}, since one of {:?} was taken",
                record.address_blocks, fallback.address_blocks
            );
        }
        self.publish_services();
        Ok(instance)
    }
}
