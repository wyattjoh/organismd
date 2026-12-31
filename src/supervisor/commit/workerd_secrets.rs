//! Secret set lifetime under the App's Commit lock.

use std::sync::Arc;
use std::time::Duration;

use super::{Error, Supervisor};
use crate::registry::Record;
use crate::secrets::commit_sets::{self, SecretBindings, SetId, identity_required};
use crate::state::Authority;

const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(10);

impl Supervisor {
    pub(in crate::supervisor) async fn stage_workerd_secrets(
        &self,
        record: &Record,
        secrets: &SecretBindings,
    ) -> Result<Option<SetId>, Error> {
        if secrets.is_empty() {
            return Ok(None);
        }
        let sealer = self
            .sealer
            .as_ref()
            .ok_or_else(|| Error::Conflict(identity_required()))?;
        commit_sets::stage(
            &self.bucket,
            sealer,
            &record.app.name,
            record.created,
            secrets,
        )
        .await
        .map(Some)
        .map_err(Error::Internal)
    }

    pub(in crate::supervisor) async fn load_workerd_secrets(
        &self,
        record: &Record,
    ) -> Result<SecretBindings, Error> {
        let Some(id) = &record.secret_set else {
            return Ok(SecretBindings::new());
        };
        let sealer = self
            .sealer
            .as_ref()
            .ok_or_else(|| Error::Conflict(identity_required()))?;
        commit_sets::load(&self.bucket, sealer, &record.app.name, record.created, id)
            .await
            .map_err(Error::Internal)
    }

    /// An unresolved Registry CAS may still name this set. Let the sweeper
    /// reclaim it only after a fencing write in that case.
    pub(in crate::supervisor) async fn discard_workerd_secrets(
        &self,
        fallback: &Record,
        id: Option<&SetId>,
    ) {
        let Some(id) = id else {
            return;
        };
        let name = &fallback.app.name;
        if self.unrepaired.lock().unwrap().contains_key(name) {
            return;
        }
        if let Err(error) = commit_sets::discard(&self.bucket, name, fallback.created, id).await {
            eprintln!(
                "organismd: could not discard App {name}'s unused Commit secret set: {error:#}"
            );
        }
    }

    /// Reclaim superseded sets only after the new Registry record was
    /// acknowledged and the earlier Instance has stopped.
    pub(in crate::supervisor) async fn prune_workerd_secrets(&self, record: &Record) {
        let name = &record.app.name;
        if let Err(error) = commit_sets::prune(
            &self.bucket,
            name,
            record.created,
            record.secret_set.as_ref(),
        )
        .await
        {
            eprintln!("organismd: could not prune App {name}'s Commit secret sets: {error:#}");
        }
    }

    /// A failed or fenced PUT can land after an empty scan, even after the
    /// App was deleted. Keep scanning the namespace for the life of the
    /// Bucket lease instead of remembering only keys acknowledged to us.
    pub(crate) fn spawn_workerd_secret_reconciliation(self: &Arc<Self>) {
        let supervisor = self.clone();
        let tracked = self.workerd_tasks.subscribe();
        tokio::spawn(async move {
            let _tracked = tracked;
            loop {
                let inventory = tokio::select! {
                    biased;
                    _ = supervisor.cleanup_stop.cancelled() => return,
                    _ = supervisor.bucket.fence().cancelled() => return,
                    inventory = tokio::time::timeout(READ_TIMEOUT, commit_sets::inventory(&supervisor.bucket)) => inventory,
                };
                match inventory {
                    Ok(Ok(sets)) => {
                        for ((name, created), ids) in sets {
                            if supervisor.cleanup_stop.is_cancelled()
                                || supervisor.bucket.fence().is_cancelled()
                            {
                                return;
                            }
                            if let Err(error) = supervisor
                                .reconcile_workerd_secret_sets(&name, created, ids)
                                .await
                            {
                                eprintln!(
                                    "organismd: could not reconcile App {name}'s Commit secret sets: {}",
                                    error.message()
                                );
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        eprintln!("organismd: could not list Commit secret sets: {error:#}")
                    }
                    Err(_) => eprintln!("organismd: listing Commit secret sets timed out"),
                }
                tokio::select! {
                    biased;
                    _ = supervisor.cleanup_stop.cancelled() => return,
                    _ = supervisor.bucket.fence().cancelled() => return,
                    _ = tokio::time::sleep(SWEEP_INTERVAL) => (),
                }
            }
        });
    }

    async fn reconcile_workerd_secret_sets(
        &self,
        name: &str,
        created: u64,
        mut ids: Vec<SetId>,
    ) -> Result<(), Error> {
        let lock = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| entry.roll_lock.clone());
        if let Some(lock) = lock {
            // A busy Commit or an unconfirmed DELETE can settle in either
            // direction. Do not delay scans for unrelated Apps behind it.
            let Ok(_held) = lock.try_lock() else {
                return Ok(());
            };
            let snapshot = self
                .apps
                .lock()
                .unwrap()
                .get(name)
                .and_then(|entry| Arc::ptr_eq(&entry.roll_lock, &lock).then(|| entry.record()));
            let Some(record) = snapshot else {
                return Ok(());
            };
            // Nothing in a refused App's secrets namespace is swept.
            let refused = crate::supervisor::layout_refusal(name, record.layout).is_some();
            if refused || record.created < created || record.deleting {
                return Ok(());
            }
            if record.created == created {
                if !record.is_workerd() {
                    return Ok(());
                }
                ids.retain(|id| Some(id) != record.secret_set.as_ref());
                if ids.is_empty() {
                    return Ok(());
                }
                // Fence a late Registry CAS before deleting any set of the
                // current incarnation, even when its first Commit never settled.
                self.write_record(&record, &Authority::default(), record.clone())
                    .await?;
            }
            self.discard_swept_sets(name, created, ids).await?;
        } else {
            // No in-memory App: only a verified Registry record can prove
            // this incarnation is retired. New Apps never reuse its number.
            let record = tokio::time::timeout(READ_TIMEOUT, self.registry.get(name))
                .await
                .map_err(|_| {
                    Error::Internal(anyhow::anyhow!("read retired Registry entry timed out"))
                })?
                .map_err(Error::Internal)?;
            if record.is_some_and(|record| {
                record.app.name == name
                    && (record.created > created || (record.created == created && record.deleted))
            }) {
                self.discard_swept_sets(name, created, ids).await?;
            }
        }
        Ok(())
    }

    async fn discard_swept_sets(
        &self,
        name: &str,
        created: u64,
        ids: Vec<SetId>,
    ) -> Result<(), Error> {
        for id in ids {
            commit_sets::discard(&self.bucket, name, created, &id)
                .await
                .map_err(Error::Internal)?;
        }
        Ok(())
    }
}
