//! Changing a running App: recording the change in the Registry, then
//! bringing its Node in line. A Node whose environment or share of the host
//! changed is Rolled: a Node of the next generation starts beside it and
//! takes over once it serves, and the change waits for that; a share that
//! grew waits for the Node's next start. A change never touches another
//! App's Node: its share changes when it next starts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;

use super::{
    AppView, Error, Placement, Roll, Supervisor, check_incarnation, env_setting, held_starts,
    live_in, live_in_mut, remove_dir, start_failed,
};
use crate::app::{self, App, Patch};
use crate::celld::{MAX_RSS_ENV, Node, PLACEMENT_WEIGHT_ENV, Shutdown};
use crate::log::log_line;
use crate::registry::Record;
use crate::state::{self, Claim};

/// How long a Roll waits for the App's service and public route to proxy to
/// the new Node before it stops the old one anyway.
const SWAP_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_POLL: Duration = Duration::from_millis(250);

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
            self.live_entry(name, |entry| (entry.commit.clone(), entry.created))?;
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
                supervisor.roll(&name, app, claim.as_ref()).await?;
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
        if !self.celld.credentials().rotates() {
            return Err(Error::Conflict(format!(
                "App {name} has no storage credentials of its own to rotate: storageCredentials.mode is shared"
            )));
        }
        let (lock, created, managed_by) = self.live_entry(name, |entry| {
            (
                entry.commit.clone(),
                entry.created,
                entry.managed_by.clone(),
            )
        })?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let supervisor = self.clone();
        let app_name = name.to_string();
        let name = name.to_string();
        // Its own task, so a caller that goes away can't leave the App
        // between two credentials.
        tokio::spawn(async move {
            let _changing = lock.lock().await;
            let app = supervisor.live_entry(&name, |entry| {
                check_incarnation(&name, created, entry.created)?;
                if entry.runtime != Some(crate::registry::Runtime::Celld) {
                    return Err(Error::Conflict(format!(
                        "App {name} cannot rotate storage credentials without a supported Roll"
                    )));
                }
                Ok(entry.app.clone())
            })??;
            let credentials = supervisor.celld.credentials();
            let old = (credentials.rotate(&name, created).await).map_err(Error::Internal)?;
            if let Err(error) = supervisor.roll(&name, app, claim.as_ref()).await {
                if let Err(restore) = credentials.restore(&name, created, &old).await {
                    eprintln!(
                        "organismd: App {name} stays on its old storage credentials, but the rotation could not be undone: {restore:#}"
                    );
                }
                return Err(error);
            }
            credentials.retire(&name, &old).await.map_err(|error| {
                Error::Internal(error.context(format!(
                    "App {name} runs on its new storage credentials, but its old ones are still live; rotate again to replace them"
                )))
            })?;
            let view = supervisor.live_entry(&name, |entry| entry.view())?;
            Ok(supervisor.with_service(view))
        })
        .await
        .map_err(|error| {
            Error::Internal(anyhow!(
                "the rotation of App {app_name}'s storage credentials failed: {error}"
            ))
        })?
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
        let _changing = self.changing.lock().await;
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
                    if let Some(node) = &entry.node {
                        let wanted = self.node_env(&apps, &app).map_err(Error::Internal)?;
                        let exact = Limits {
                            memory: app.memory_mb != entry.app.memory_mb || app.memory_mb.is_some(),
                            weight: app.placement_weight != entry.app.placement_weight
                                || app.placement_weight.is_some(),
                        };
                        if outdated(node, &wanted, exact) {
                            return Ok(Some(app));
                        }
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
            // The Node runs the App's config, whatever a failed Roll said
            // about an earlier one.
            entry.roll = None;
        })?;
        self.changed.notify_one();
        self.publish_services();
        Ok(None)
    }

    /// Rolls the App onto `app`, its changed config: a Node of the next
    /// generation starts with it beside the App's Node, on its own port and
    /// data directory, and takes over once it serves, when the change is
    /// recorded. Until then the App's Node, a crash restart of it included,
    /// keeps its config. Runs with the App's lock held.
    async fn roll(
        self: &Arc<Self>,
        name: &str,
        app: App,
        claim: Option<&Claim>,
    ) -> Result<(), Error> {
        let created = self.live_entry(name, |entry| entry.created)?;
        let base = self.node_base(name, created).await;
        let (incoming, deployed) = {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = live_in(&apps, name)?;
            let generation = entry.generation + 1;
            let deployed = entry.version.is_some();
            // The selector names a member the App doesn't serve, which the
            // new Node would serve.
            if held_starts(entry).is_some() {
                let why = format!(
                    "App {name}'s last Commit is not rolled back yet, so no Node of it may start"
                );
                return Err(rolled_back(name, generation, Error::Conflict(why)));
            }
            // The new Node takes the other slot of the App's block.
            let placement = Placement::Stay(entry.public_port());
            // A Roll a daemon crash cut short leaves its Node's data behind.
            let spawned = base.and_then(|base| {
                remove_dir(&self.node_dir(name, generation))?;
                self.spawn_node(&apps, &app, generation, 0, placement, base)
            });
            let entry = apps.get_mut(name).expect("live");
            let incoming = match spawned {
                Ok(incoming) => Arc::new(incoming),
                Err(error) => {
                    let error = error.context(format!("start Node {generation}"));
                    entry.roll = Some(Roll {
                        generation,
                        node: None,
                        error: Some(format!("{error:#}")),
                    });
                    self.changed.notify_one();
                    return Err(rolled_back(name, generation, start_failed(name, error)));
                }
            };
            entry.roll = Some(Roll {
                generation,
                node: Some(incoming.clone()),
                error: None,
            });
            self.changed.notify_one();
            (incoming, deployed)
        };
        log_line(
            false,
            &format!("[{name}]"),
            &format!(
                "organism: rolling to Node {} on public port {} with a changed config",
                incoming.name, incoming.public
            ),
        );
        let swapped = async {
            self.wait_serving(name, &incoming, deployed).await?;
            self.swap(name, &incoming, app, claim).await
        }
        .await;
        match swapped {
            Ok(Some(old)) => {
                self.retire(name, &old).await;
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(error) => {
                self.abandon(name, &incoming, &error).await;
                Err(rolled_back(name, incoming.generation, error))
            }
        }
    }

    /// Waits, up to `celld.rollTimeoutSeconds`, until the Roll's `incoming`
    /// Node passes celld's health check and, once the App has a Deployment,
    /// serves it. Fails at once should the Node exit or the App go.
    async fn wait_serving(&self, name: &str, incoming: &Node, deployed: bool) -> Result<(), Error> {
        let deadline = Instant::now() + self.roll_timeout;
        loop {
            self.refuse_while_closing()?;
            self.live_entry(name, |_| ())?;
            if !incoming.running() {
                let failure = incoming.failure().map(|failure| format!(": {failure}"));
                return Err(Error::Internal(anyhow!(
                    "Node {} exited before it served{}",
                    incoming.name,
                    failure.unwrap_or_default()
                )));
            }
            // Before a Deployment there is nothing to serve.
            if !deployed
                || (incoming.check_health().await && incoming.announced_operator().is_some())
            {
                self.changed.notify_one();
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Internal(anyhow!(
                    "Node {} did not serve within {}s (celld.rollTimeoutSeconds)",
                    incoming.name,
                    self.roll_timeout.as_secs()
                )));
            }
            tokio::select! {
                () = tokio::time::sleep(HEALTH_POLL) => {}
                () = incoming.exited() => {}
            }
        }
    }

    /// Records the change to `app` with the Roll's `incoming` Node, its
    /// generation and port, in the App's Registry record, under the
    /// change's Stack lease, then makes it the App's Node and points the
    /// App's service at it. Returns the Node it took over from, if any, to
    /// retire. The record lands first, so a daemon that dies after it
    /// starts the new generation again, whose data directory is still there.
    async fn swap(
        self: &Arc<Self>,
        name: &str,
        incoming: &Arc<Node>,
        app: App,
        claim: Option<&Claim>,
    ) -> Result<Option<Arc<Node>>, Error> {
        let _changing = self.changing.lock().await;
        self.refuse_while_closing()?;
        let (record, fallback) = {
            let apps = self.apps.lock().unwrap();
            let entry = live_in(&apps, name)?;
            // Another App may have taken budget while the Node started.
            self.check_budget(&apps, &app)?;
            let fallback = entry.record();
            let record = Record {
                app,
                generation: incoming.generation,
                port: incoming.public.port(),
                ..fallback.clone()
            };
            (record, fallback)
        };
        self.write_record(&record, claim, fallback).await?;
        let old = {
            let mut apps = self.apps.lock().unwrap();
            // The record names the new Node now, so it is the App's even if
            // organismd started stopping meanwhile.
            let entry = live_in_mut(&mut apps, name)?;
            let held = (entry.roll.as_ref())
                .and_then(|roll| roll.node.as_ref())
                .is_some_and(|node| Arc::ptr_eq(node, incoming));
            if !held {
                return Err(Error::Conflict(format!("App {name} changed meanwhile")));
            }
            entry.app = record.app;
            entry.roll = None;
            entry.generation = incoming.generation;
            entry.port = incoming.public.port();
            let old = entry.node.replace(incoming.clone());
            if let Some(old) = &old {
                old.retire();
            }
            if !self.closing.load(std::sync::atomic::Ordering::SeqCst) {
                self.supervise(name.to_string(), incoming.clone());
            }
            self.changed.notify_one();
            old
        };
        self.publish_services();
        log_line(
            false,
            &format!("[{name}/{}]", incoming.name),
            &format!(
                "organism: serving on public port {} after the Roll",
                incoming.public
            ),
        );
        Ok(old)
    }

    /// Stops the Node a Roll took over from once its service proxies to the
    /// new one, handing its cells to the new Node, then deletes its data
    /// directory: its generation never starts again.
    async fn retire(&self, name: &str, old: &Node) {
        let port = old.public.port();
        let (served, routed) = tokio::join!(
            async {
                match &self.tailscale {
                    Some(tailscale) => tailscale.unserved(port, SWAP_TIMEOUT).await,
                    None => true,
                }
            },
            async {
                match &self.public {
                    Some(public) => public.unserved(name, port, SWAP_TIMEOUT).await,
                    None => true,
                }
            },
        );
        for (left, by) in [(served, "Serve"), (routed, "Pingap")] {
            if left {
                continue;
            }
            log_line(
                true,
                &format!("[{name}/{}]", old.name),
                &format!(
                    "organism: {by} still proxied to public port {} after {}s; stopping the Node anyway",
                    old.public,
                    SWAP_TIMEOUT.as_secs()
                ),
            );
        }
        old.stop(Shutdown::Handoff).await;
        self.remove_node_dir(name, old.generation);
    }

    /// Stops a Roll's `incoming` Node, which didn't serve, handing off any
    /// cells it took meanwhile, deletes its data directory, and reports the
    /// failed Roll; the App's Node keeps serving as it was.
    async fn abandon(&self, name: &str, incoming: &Arc<Node>, error: &Error) {
        let message = error.message();
        log_line(
            true,
            &format!("[{name}/{}]", incoming.name),
            &format!("organism: the Roll failed, so the Node stops: {message}"),
        );
        incoming.retire();
        incoming.stop(Shutdown::Handoff).await;
        self.remove_node_dir(name, incoming.generation);
        let mut apps = self.apps.lock().unwrap();
        if let Some(roll) = (apps.get_mut(name)).and_then(|entry| entry.roll.as_mut())
            && roll
                .node
                .as_ref()
                .is_some_and(|node| Arc::ptr_eq(node, incoming))
        {
            roll.node = None;
            roll.error = Some(message);
        }
        self.changed.notify_one();
    }

    fn remove_node_dir(&self, name: &str, generation: u64) {
        if let Err(error) = remove_dir(&self.node_dir(name, generation)) {
            log_line(
                true,
                &format!("[{name}/{generation}]"),
                &format!("organism: could not delete the Node's data: {error:#}"),
            );
        }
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

/// A failed Roll's error: the change isn't recorded, and the App's Node
/// keeps serving as it was.
fn rolled_back(name: &str, generation: u64, error: Error) -> Error {
    let why = format!(
        "the change to App {name} was not applied: its Roll to Node {generation} failed, so its Node keeps serving its config: {}",
        error.message()
    );
    match error {
        Error::Conflict(_) => Error::Conflict(why),
        Error::Forbidden(_) => Error::Forbidden(why),
        Error::NotFound(_) => Error::NotFound(why),
        Error::Invalid(_) | Error::Internal(_) => Error::Internal(anyhow!(why)),
    }
}

/// The settings that are the Node's share of the host.
const SHARE_ENV: [&str; 2] = [MAX_RSS_ENV, PLACEMENT_WEIGHT_ENV];

/// One flag per share of the host: memory, then placement weight.
#[derive(Clone, Copy)]
struct Limits {
    memory: bool,
    weight: bool,
}

/// Whether the Node must be replaced to run with the `wanted` environment:
/// the App's own settings changed, a share in `exact` differs, or another
/// share shrank. A share that only grew waits for the Node's next start, so
/// it costs no restart.
fn outdated(node: &Node, wanted: &[(String, String)], exact: Limits) -> bool {
    let own = |env: &[(String, String)]| {
        env.iter()
            .filter(|(key, _)| !SHARE_ENV.contains(&key.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    };
    let moved = SHARE_ENV
        .into_iter()
        .zip([exact.memory, exact.weight])
        .any(
            |(key, exact)| match (env_setting(&node.env, key), env_setting(wanted, key)) {
                (Some(held), Some(share)) if exact => held != share,
                (Some(held), Some(share)) => held > share,
                (held, share) => held != share,
            },
        );
    own(&node.env) != own(wanted) || moved
}
