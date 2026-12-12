//! Secret set lifetime under the App's Commit lock.

use super::{Error, Supervisor};
use crate::registry::Record;
use crate::secrets::commit_sets::{self, SecretBindings, SetId, identity_required};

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
            .secrets
            .commit_sealer()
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
            .secrets
            .commit_sealer()
            .ok_or_else(|| Error::Conflict(identity_required()))?;
        commit_sets::load(&self.bucket, sealer, &record.app.name, record.created, id)
            .await
            .map_err(Error::Internal)
    }

    /// After candidate failure, discard only if no late Registry CAS could
    /// still name it. An unresolved CAS may win across daemon restart.
    pub(in crate::supervisor) async fn discard_workerd_secrets(
        &self,
        fallback: &Record,
        id: Option<&SetId>,
    ) {
        let name = &fallback.app.name;
        let uncertain = self.unrepaired.lock().unwrap().contains_key(name);
        if let Some(id) = id
            && !uncertain
            && let Err(error) = commit_sets::discard(&self.bucket, name, fallback.created, id).await
        {
            eprintln!(
                "organismd: could not discard App {name}'s unused Commit secret set: {error:#}"
            );
        }
    }

    /// Reclaim superseded sets only after the new Registry record was
    /// acknowledged and the earlier candidate/Instance has stopped.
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
}
