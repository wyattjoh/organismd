//! Secret set lifetime under the App's Commit lock.

use std::sync::Arc;
use std::time::Duration;

use super::{Error, Supervisor};
use crate::registry::Record;
use crate::secrets::commit_sets::{self, SecretBindings, SetId, identity_required};

impl Supervisor {
    pub(in crate::supervisor) async fn stage_workerd_secrets(
        self: &Arc<Self>,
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
        match commit_sets::stage(
            &self.bucket,
            sealer,
            &record.app.name,
            record.created,
            secrets,
        )
        .await
        {
            Ok(id) => Ok(Some(id)),
            Err(error) => {
                // A refused or lost PUT acknowledgement is not proof of absence.
                self.retry_workerd_secret_cleanup(record);
                Err(Error::Internal(error))
            }
        }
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

    /// After candidate failure, discard only if no late Registry CAS could
    /// still name it. An unresolved CAS may win across daemon restart.
    pub(in crate::supervisor) async fn discard_workerd_secrets(
        self: &Arc<Self>,
        fallback: &Record,
        id: Option<&SetId>,
    ) {
        let Some(id) = id else {
            return;
        };
        let name = &fallback.app.name;
        if self.unrepaired.lock().unwrap().contains_key(name) {
            self.retry_workerd_secret_cleanup(fallback);
            return;
        }
        if let Err(error) = commit_sets::discard(&self.bucket, name, fallback.created, id).await {
            eprintln!(
                "organismd: could not discard App {name}'s unused Commit secret set: {error:#}"
            );
            self.retry_workerd_secret_cleanup(fallback);
        }
    }

    /// Reclaim superseded sets only after the new Registry record was
    /// acknowledged and the earlier candidate/Instance has stopped.
    pub(in crate::supervisor) async fn prune_workerd_secrets(self: &Arc<Self>, record: &Record) {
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
            self.retry_workerd_secret_cleanup(record);
        }
    }

    /// Clean up idle Apps after a crash before first publication, and retry
    /// transient storage errors. Resolve the kept reference under the App's
    /// lock; any intervening Roll or DELETE has settled before we get here.
    pub(in crate::supervisor) fn retry_workerd_secret_cleanup(self: &Arc<Self>, record: &Record) {
        let supervisor = self.clone();
        let name = record.app.name.clone();
        let created = record.created;
        tokio::spawn(async move {
            for delay in [1, 4, 16] {
                tokio::select! {
                    biased;
                    _ = supervisor.cleanup_stop.cancelled() => return,
                    _ = supervisor.bucket.fence().cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(delay)) => (),
                }
                match supervisor
                    .reconcile_workerd_secret_sets(&name, created)
                    .await
                {
                    Ok(()) => return,
                    Err(error) => eprintln!(
                        "organismd: could not reconcile App {name}'s Commit secret sets: {}",
                        error.message()
                    ),
                }
            }
        });
    }

    async fn reconcile_workerd_secret_sets(&self, name: &str, created: u64) -> Result<(), Error> {
        let Ok(lock) = self.live_entry(name, |entry| entry.commit.clone()) else {
            return Ok(());
        };
        let _held = tokio::select! {
            biased;
            _ = self.cleanup_stop.cancelled() => return Ok(()),
            _ = self.bucket.fence().cancelled() => return Ok(()),
            lock = lock.lock() => lock,
        };
        let Ok(record) = self.live_entry(name, |entry| entry.record()) else {
            return Ok(());
        };
        if record.created != created {
            return Ok(());
        }
        if !commit_sets::has_superseded(&self.bucket, name, created, record.secret_set.as_ref())
            .await
            .map_err(Error::Internal)?
        {
            return Ok(());
        }
        // Fence an interrupted Registry CAS before deleting anything. The
        // record might be idle precisely because the first Commit crashed.
        self.write_record(&record, None, record.clone()).await?;
        commit_sets::prune(&self.bucket, name, created, record.secret_set.as_ref())
            .await
            .map_err(Error::Internal)?;
        Ok(())
    }
}
