//! Changing a running App: recording the change in the Registry, then
//! rolling its workerd Instance onto it when the change needs one.

use std::sync::Arc;

use anyhow::anyhow;

use super::{AppView, Error, Supervisor, check_incarnation, live_in};
use crate::app::{self, App, Patch};
use crate::registry::Record;
use crate::state::{self, Claim};

impl Supervisor {
    /// Applies `patch` to the App: refused when it no longer fits the host
    /// budget, then written to the Registry, at once when the App's Node
    /// can keep running, or else by the Roll that brings it a Node with the
    /// new config, once that Node serves. A Roll that fails leaves the App,
    /// its Registry record and its Node as they were. Other Apps' Nodes keep
    /// their share until they next start. A change that presents a Stack
    /// lease is refused, before anything is written, unless the lease is
    /// live and its stack and stage manage the App, and its Registry write
    /// is abandoned the moment the lease stops being live. Once that write
    /// lands the change is the App's whatever becomes of the lease; the
    /// change then answers 409 if the lease was lost before it finished.
    pub async fn update(
        self: &Arc<Self>,
        name: &str,
        patch: Patch,
        claim: Option<Claim>,
    ) -> Result<AppView, Error> {
        let (lock, created) =
            self.live_entry(name, |entry| (entry.roll_lock.clone(), entry.created))?;
        let supervisor = self.clone();
        let name = name.to_string();
        // Its own task, so a caller that goes away can't leave the change
        // half rolled out.
        tokio::spawn(async move {
            let _changing = lock.lock().await;
            if let Some(app) = supervisor
                .record_change(&name, created, patch, claim.clone())
                .await?
            {
                let workerd = supervisor.live_entry(&name, |entry| {
                    (entry.runtime == Some(crate::registry::Runtime::Workerd))
                        .then(|| entry.deployed.clone())
                        .flatten()
                })?;
                let Some(committed) = workerd else {
                    return Err(Error::Internal(anyhow!(
                        "App {name} has no committed workerd App Config to Roll"
                    )));
                };
                supervisor.commit_workerd(&name, created, committed, super::commit::RollChange::Settings(app), None, claim.as_ref()).await?;
            }
            let view = supervisor.live_entry(&name, |entry| entry.view())?;
            let view = supervisor.with_service(view);
            state::check(claim.as_ref()).await.map_err(|refused| {
                refused.map_conflict(|why| format!(
                    "the change to App {name} is recorded and rolled out, but its Stack lease was lost before it finished: {why}"
                ))
            })?;
            Ok(view)
        })
        .await
        .map_err(|error| Error::Internal(anyhow!("the change to App failed: {error}")))?
    }

    /// Rotates the App's storage credentials: new ones are issued and
    /// proved beside the App's, the App is Rolled onto them, and its old
    /// ones are revoked once the old Node has stopped. A Roll that fails
    /// leaves the App on its old credentials and revokes the new. Refused
    /// in `shared` mode, where Apps hold organismd's own.
    pub async fn rotate_storage_credentials(
        self: &Arc<Self>,
        name: &str,
        claim: Option<Claim>,
    ) -> Result<AppView, Error> {
        if !self.storage.credentials().rotates() {
            return Err(Error::Conflict(format!(
                "App {name} has no storage credentials of its own to rotate: storageCredentials.mode is shared"
            )));
        }
        let (_lock, created, managed_by) = self.live_entry(name, |entry| {
            (
                entry.roll_lock.clone(),
                entry.created,
                entry.managed_by.clone(),
            )
        })?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        check_incarnation(name, created, self.live_entry(name, |entry| entry.created)?)?;
        // The workerd Roll doesn't reissue an App's storage credentials yet.
        Err(Error::Conflict(format!(
            "App {name} cannot rotate storage credentials without a supported Roll"
        )))
    }

    /// Records the change to incarnation `created` of the App, unless its
    /// Node has to be Rolled to run it: then returns the changed App,
    /// unrecorded, for the Roll. A share of the host that only grew because
    /// other Apps changed waits for the Node's next start; an explicit
    /// limit, and any limit this change sets, rolls out whichever way it
    /// moved.
    async fn record_change(
        &self,
        name: &str,
        created: u64,
        patch: Patch,
        claim: Option<Claim>,
    ) -> Result<Option<App>, Error> {
        let _settings = self.app_settings.lock().await;
        self.refuse_while_closing()?;
        // Neither a create nor, while this change holds the App's lock, a
        // delete can replace the App from here on.
        let (managed_by, fallback) = {
            let apps = self.apps.lock().unwrap();
            let entry = live_in(&apps, name)?;
            check_incarnation(name, created, entry.created)?;
            (entry.managed_by.clone(), entry.record())
        };
        let takeover = takeover_of(name, &patch, fallback.app.owner.as_deref(), claim.as_ref())?;
        // A takeover moves the App to the stack and stage whose lease it
        // presents, whichever managed it before, unless a deploy token
        // presents it: then only from a stage of its own Scope.
        match (&takeover, &claim) {
            (Some(_), Some(claim)) => claim.check_takeover(name, managed_by.as_ref()).await?,
            _ => state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?,
        }
        let record = {
            let apps = self.apps.lock().unwrap();
            let entry = live_in(&apps, name)?;
            match (takeover, &claim) {
                // It changes nothing the Node runs, so it never Rolls.
                (Some(owner), Some(claim)) => {
                    // A takeover can't carry `env`, so it keeps whatever
                    // key organism refuses the App's record holds.
                    let (app, warnings) = App {
                        owner: Some(owner),
                        ..entry.app.clone()
                    }
                    .restored()
                    .map_err(Error::Invalid)?;
                    app::log_warnings(&warnings);
                    Record {
                        app,
                        managed_by: Some(claim.managed_by.clone()),
                        previous_owner: entry.app.owner.clone(),
                        ..entry.record()
                    }
                }
                _ => {
                    let (app, warnings) = patch.applied(&entry.app).map_err(Error::Invalid)?;
                    self.check_budget(&apps, &app)?;
                    app::log_warnings(&warnings);
                    if entry.runtime == Some(crate::registry::Runtime::Workerd)
                        && entry.deployed.is_some()
                        && app.memory_mb != entry.app.memory_mb
                    {
                        return Ok(Some(app));
                    }
                    Record {
                        app,
                        ..entry.record()
                    }
                }
            }
        };
        self.write_record(&record, claim.as_ref(), fallback).await?;
        self.live_entry(name, |entry| {
            entry.app = record.app;
            entry.managed_by = record.managed_by;
            entry.previous_owner = record.previous_owner;
        })?;
        self.changed.notify_one();
        self.publish_services();
        Ok(None)
    }
}

/// The owner `patch` takes App `name`, owned by `owner`, over for, or
/// `None` when it leaves the owner as it is. A changed owner needs `adopt`,
/// and a takeover needs the Stack lease of the deploy taking it and no
/// other change, so it never Rolls.
fn takeover_of(
    name: &str,
    patch: &Patch,
    owner: Option<&str>,
    claim: Option<&Claim>,
) -> Result<Option<String>, Error> {
    let Some(wanted) = (patch.owner.as_deref()).filter(|wanted| Some(*wanted) != owner) else {
        if patch.adopt && patch.owner.is_none() {
            return Err(Error::Invalid(format!(
                "adopt: names no owner to take App {name} over for"
            )));
        }
        return Ok(None);
    };
    if !patch.adopt {
        return Err(Error::Conflict(format!(
            "App {name} is owned by {}, not {wanted}; take it over with `adopt: true` (`alchemy deploy --adopt`)",
            owner.unwrap_or("no one")
        )));
    }
    if claim.is_none() {
        return Err(Error::Invalid(format!(
            "adopt: taking App {name} over needs the Stack lease of the deploy taking it"
        )));
    }
    if patch.changes_settings() {
        return Err(Error::Invalid(format!(
            "adopt: a takeover of App {name} changes only its owner; send other changes in another PATCH"
        )));
    }
    Ok(Some(wanted.to_string()))
}
