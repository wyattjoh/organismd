//! Changing a running App: recording the change in the Registry, then
//! rolling its workerd Instance onto it when the change needs one.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::anyhow;

use super::{AppView, Entry, Error, Supervisor, check_incarnation, live_in, present_in};
use crate::app::{self, App, Patch};
use crate::registry::Record;
use crate::state::Authority;

impl Supervisor {
    /// Applies `patch` to the App: refused when it no longer fits the host
    /// budget, then written to the Registry, at once when the App's Instance
    /// can keep running, or else by the Roll that brings it an Instance with the
    /// new config, once that Instance serves. A Roll that fails leaves the App,
    /// its Registry record and its Instance as they were. Other Apps' Instances keep
    /// their share until they next start. A change that presents a Stack
    /// lease is refused, before anything is written, unless the lease is
    /// live and its stack and stage manage the App, and its Registry write
    /// is abandoned the moment the lease stops being live. Once that write
    /// lands the change is the App's whatever becomes of the lease; the
    /// change then answers 409 if the lease was lost before it finished.
    /// An App held after a failed import takes a new memory limit, which its
    /// next import or start uses, and `protect`, and no other change.
    pub async fn update(
        self: &Arc<Self>,
        name: &str,
        patch: Patch,
        authority: Authority,
    ) -> Result<AppView, Error> {
        let fits_held = patch.fits_held();
        let (lock, created) = self.changing_entry(name, fits_held, |entry| {
            (entry.roll_lock.clone(), entry.created)
        })?;
        let supervisor = self.clone();
        let name = name.to_string();
        // Its own task, so a caller that goes away can't leave the change
        // half rolled out.
        tokio::spawn(async move {
            let _changing = lock.lock().await;
            if let Some(app) = supervisor
                .record_change(&name, created, patch, authority.clone())
                .await?
            {
                let workerd = supervisor.live_entry(&name, |entry| {
                    (entry.is_workerd())
                        .then(|| entry.deployed.clone())
                        .flatten()
                })?;
                let Some(committed) = workerd else {
                    return Err(Error::Internal(anyhow!(
                        "App {name} has no committed workerd App Config to Roll"
                    )));
                };
                supervisor
                    .commit_workerd(
                        &name,
                        created,
                        committed,
                        super::commit::RollChange::Settings(app),
                        None,
                        &authority,
                    )
                    .await?;
            }
            let view = supervisor.changing_entry(&name, fits_held, |entry| entry.view())?;
            let view = supervisor.with_service(view);
            let done = format!("the change to App {name} is recorded and rolled out");
            authority
                .check()
                .await
                .map_err(|refused| refused.after(&done, "change"))?;
            Ok(view)
        })
        .await
        .map_err(|error| Error::Internal(anyhow!("the change to App failed: {error}")))?
    }

    /// Rotates the App's storage credentials without a Roll: new ones are
    /// issued and proved beside the App's, the storage endpoint signs with
    /// them, each running Instance's credentials file is replaced by rename
    /// (its R2 proxy rereads it, so its PID and generation stay), and, once the
    /// Instance still answers, the old ones are revoked. A failure before then puts
    /// the old ones back and revokes the new. Refused in `shared` mode,
    /// where Apps hold organismd's own.
    pub async fn rotate_storage_credentials(
        self: &Arc<Self>,
        name: &str,
        authority: Authority,
    ) -> Result<AppView, Error> {
        // Refused for its layout ahead of any other reason.
        if let Some(reason) = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .and_then(|app| app.refusal())
        {
            return Err(Error::Conflict(reason));
        }
        if !self.storage.credentials().rotates() {
            return Err(Error::Conflict(format!(
                "App {name} has no storage credentials of its own to rotate: storageCredentials.mode is shared"
            )));
        }
        let (lock, created, managed_by) = self.live_entry(name, |entry| {
            (
                entry.roll_lock.clone(),
                entry.created,
                entry.managed_by.clone(),
            )
        })?;
        authority.check_for(name, managed_by.as_ref()).await?;
        // Held across the rotation, so no Roll or restart starts an Instance
        // on credentials about to be replaced.
        let _roll = lock.lock().await;
        self.refuse_while_closing()?;
        // A takeover may have moved the App to another stack meanwhile.
        let (managed_by, instance) = self.live_entry(name, |entry| {
            check_incarnation(name, created, entry.created)?;
            let instance = entry.workerd.clone();
            Ok::<_, Error>((
                entry.managed_by.clone(),
                instance.filter(|instance| instance.running()),
            ))
        })??;
        authority.check_for(name, managed_by.as_ref()).await?;
        let credentials = self.storage.credentials();
        let old = credentials.rotate(name, created).await.map_err(|error| {
            Error::Internal(error.context(format!("rotate App {name}'s storage credentials")))
        })?;
        if let Some(instance) = instance
            && let Err(error) = self.swap_credentials(name, &instance, &old).await
        {
            if let Err(restore) = credentials.restore(name, created, &old).await {
                eprintln!(
                    "organismd: could not put App {name} back on its old storage credentials: {restore:#}"
                );
            }
            return Err(Error::Internal(error.context(format!(
                "App {name} stays on its old storage credentials"
            ))));
        }
        credentials.retire(name, created, &old).await.map_err(|error| {
            Error::Internal(error.context(format!(
                "App {name} runs on its new storage credentials, but its old ones are not revoked yet"
            )))
        })?;
        let view = self.live_entry(name, |entry| entry.view())?;
        Ok(self.with_service(view))
    }

    /// Replaces `instance`'s credentials file by rename with the App's current
    /// credentials and confirms the Instance is still alive and ready on
    /// them; on failure puts `old` back in the file.
    async fn swap_credentials(
        &self,
        name: &str,
        instance: &Arc<super::workerd_instance::WorkerdInstance>,
        old: &crate::config::Credentials,
    ) -> anyhow::Result<()> {
        let new = self.app_credentials(name)?;
        let file = &instance.credentials;
        let put = |credentials: &crate::config::Credentials| {
            file.rotate(
                &credentials.access_key_id,
                &credentials.secret_access_key,
                credentials.session_token.as_deref(),
            )
        };
        put(&new)?;
        let confirmed = async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if !instance.running() {
                    anyhow::bail!("the Instance exited after its credentials were replaced");
                }
                if instance.answers_ready().await {
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "the Instance did not answer ready after its credentials were replaced"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        .await;
        if let Err(error) = confirmed {
            if let Err(put_back) = put(old) {
                eprintln!(
                    "organismd: could not put App {name}'s old credentials file back: {put_back:#}"
                );
            }
            return Err(error);
        }
        Ok(())
    }

    /// [`Supervisor::live_entry`] for a PATCH; see [`changing_in`].
    fn changing_entry<T>(
        &self,
        name: &str,
        fits_held: bool,
        read: impl FnOnce(&mut Entry) -> T,
    ) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        changing_in(&apps, name, fits_held)?;
        Ok(read(apps.get_mut(name).expect("present")))
    }

    /// Records the change to incarnation `created` of the App, unless its
    /// Instance has to be Rolled to run it: then returns the changed App,
    /// unrecorded, for the Roll. A share of the host that only grew because
    /// other Apps changed waits for the Instance's next start; an explicit
    /// limit, and any limit this change sets, rolls out whichever way it
    /// moved.
    async fn record_change(
        &self,
        name: &str,
        created: u64,
        patch: Patch,
        authority: Authority,
    ) -> Result<Option<App>, Error> {
        let _settings = self.app_settings.lock().await;
        self.refuse_while_closing()?;
        let fits_held = patch.fits_held();
        // Neither a create nor, while this change holds the App's lock, a
        // delete can replace the App from here on.
        let (managed_by, fallback) = {
            let apps = self.apps.lock().unwrap();
            let entry = changing_in(&apps, name, fits_held)?;
            check_incarnation(name, created, entry.created)?;
            (entry.managed_by.clone(), entry.record())
        };
        let takeover = takeover_of(
            name,
            &patch,
            fallback.app.owner.as_deref(),
            managed_by.is_some(),
            authority.managed_by().is_some(),
        )?;
        // A takeover moves the App to the stack and stage whose lease it
        // presents, whichever managed it before, unless a deploy token
        // presents it: then only from a stage of its own Scope.
        match &takeover {
            Some(_) => authority.check_takeover(name, managed_by.as_ref()).await?,
            None => authority.check_for(name, managed_by.as_ref()).await?,
        }
        let record = {
            let apps = self.apps.lock().unwrap();
            let entry = changing_in(&apps, name, fits_held)?;
            match (takeover, authority.managed_by()) {
                // It changes nothing the Instance runs, so it never Rolls.
                (Some(owner), Some(manager)) => {
                    // A takeover can't carry `env`, so it keeps whatever
                    // key organism refuses the App's record holds.
                    // Binding an App to the stack that already owns it takes it
                    // from no one.
                    let previous_owner = if entry.app.owner.as_ref() == Some(&owner) {
                        entry.previous_owner.clone()
                    } else {
                        entry.app.owner.clone()
                    };
                    let (app, warnings) = App {
                        owner: Some(owner),
                        ..entry.app.clone()
                    }
                    .restored()
                    .map_err(Error::Invalid)?;
                    app::log_warnings(&warnings);
                    Record {
                        app,
                        managed_by: Some(manager.clone()),
                        previous_owner,
                        ..entry.record()
                    }
                }
                _ => {
                    let (app, warnings) = patch.applied(&entry.app).map_err(Error::Invalid)?;
                    // Any other change, such as turning protection off, takes no
                    // memory, so it goes on though the budget was lowered since.
                    if app.memory_mb != entry.app.memory_mb {
                        self.check_budget(&apps, &app)?;
                    }
                    app::log_warnings(&warnings);
                    if entry.is_workerd()
                        && entry.deployed.is_some()
                        // Held after a failed import, it has nothing to Roll.
                        && entry.copying.is_none()
                        && (app.memory_mb != entry.app.memory_mb
                            || app.record_requests != entry.app.record_requests)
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
        self.write_record(&record, &authority, fallback).await?;
        self.changing_entry(name, fits_held, |entry| {
            entry.app = record.app;
            entry.managed_by = record.managed_by;
            entry.previous_owner = record.previous_owner;
        })?;
        self.changed.notify_one();
        self.publish_services();
        Ok(None)
    }
}

/// [`live_in`] for a PATCH, which may change the memory limit and `protect` of
/// an App held after a failed import: a repeat may need more, a delete needs
/// protection off, and no Instance runs.
fn changing_in<'a>(
    apps: &'a BTreeMap<String, Entry>,
    name: &str,
    fits_held: bool,
) -> Result<&'a Entry, Error> {
    let entry = present_in(apps, name)?;
    let failed = (entry.copying.as_ref()).is_some_and(|copy| copy.refusal(name).is_some());
    match failed && fits_held {
        true => Ok(entry),
        false => live_in(apps, name),
    }
}

/// The owner `patch` takes App `name`, owned by `owner`, over for, or
/// `None` when it leaves the owner as it is. A changed owner needs `adopt`,
/// and a takeover needs the Stack lease of the deploy taking it and no
/// other change, so it never Rolls. Under a lease, `adopt` naming the owner
/// of an App no stack manages is a takeover too: it binds the App, as one
/// from before leased creates, to the lease's stack and stage.
fn takeover_of(
    name: &str,
    patch: &Patch,
    owner: Option<&str>,
    managed: bool,
    leased: bool,
) -> Result<Option<String>, Error> {
    let binds = patch.adopt && !managed && leased;
    let Some(wanted) = (patch.owner.as_deref()).filter(|wanted| Some(*wanted) != owner || binds)
    else {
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
    if !leased {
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
