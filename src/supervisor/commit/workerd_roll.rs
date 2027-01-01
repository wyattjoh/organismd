//! Start the first App Config or Commit its replacement in the other workerd Slot.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::candidate::CandidateClasses;
use super::d1;
use super::{
    CommitOrigin, Committed, Error, LoadedArtifacts, Supervisor, check_incarnation,
    commit_default_artifact, deployed_scripts, workerd_worker_scripts,
};
use crate::app::{self, App, CommitSettings};
use crate::artifact::Artifact;
use crate::deploys::Source;
use crate::registry::{Deployed, Record};
use crate::secrets::commit_sets::SecretBindings;
use crate::state::Authority;
use crate::supervisor::workerd_instance::{InstancePorts, WorkerdInstance};
use crate::supervisor::{Deletion, resources};
use crate::workerd::config::{
    ClassPlan, WorkerInput, preflight_class_roll, preflight_class_update, restore_class_plan,
};

pub(in crate::supervisor) enum RollChange<'a> {
    /// The secrets to Commit, and the git commit the deploy came from.
    Commit(&'a SecretBindings, Option<Source>),
    Settings(App),
}

struct CommitActivity<'a> {
    supervisor: &'a Supervisor,
    name: &'a str,
    created: u64,
}

impl Drop for CommitActivity<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.supervisor.apps.lock().unwrap().get_mut(self.name)
            && entry.created == self.created
        {
            entry.workerd_committing = false;
        }
    }
}

impl Supervisor {
    /// The caller owns the App's Roll lock. Keep the old generation and the
    /// old ingress in place until the candidate passes readiness and CAS.
    pub(in crate::supervisor) async fn commit_workerd(
        self: &Arc<Self>,
        name: &str,
        created: u64,
        commit: Deployed,
        change: RollChange<'_>,
        settings: Option<CommitSettings>,
        authority: &Authority,
    ) -> Result<Committed, Error> {
        let (fallback, old, tracked) = self.live_entry(name, |entry| {
            self.refuse_while_closing()?;
            check_incarnation(name, created, entry.created)?;
            entry.workerd_committing = true;
            Ok((
                entry.record(),
                entry.workerd.clone(),
                self.workerd_tasks.subscribe(),
            ))
        })??;
        let _activity = CommitActivity {
            supervisor: self,
            name,
            created,
        };
        let claimed = || authority.check_for(name, fallback.managed_by.as_ref());
        claimed().await?;
        self.finish_repair(name).await?;
        let mut next = fallback.clone();
        let changes_settings = settings.is_some();
        if let Some(settings) = settings {
            let (app, warnings) = settings.applied(&fallback.app).map_err(Error::Invalid)?;
            self.check_commit_budget(&app)?;
            app::log_warnings(&warnings);
            next.app = app;
        }
        let settings_roll = matches!(&change, RollChange::Settings(_));
        let origin = match &change {
            RollChange::Commit(..) => CommitOrigin::Requested,
            RollChange::Settings(_) => CommitOrigin::Recorded,
        };
        let mut loaded = LoadedArtifacts::new();
        let artifacts = self
            .load_workerd_workers(name, &commit, origin, &mut loaded)
            .await?;
        let after = inputs(name, &commit, &artifacts)?;
        let migrations = if settings_roll {
            Vec::new()
        } else {
            d1::plan(&after)?
        };
        if let RollChange::Settings(app) = &change {
            next.app = app.clone();
        }
        if !settings_roll {
            // A Commit's Registry write drops the retired App-level exposure
            // (REGISTRY-COMPAT, ADR 0013): the Workers now say it.
            next.app.tailscale = None;
            next.app.public = None;
            next.app.worker_services.clear();
            // An App already Committed keeps its Services.
            let first = fallback.deployed.is_none() && fallback.version.is_none();
            next.machine = self.commit_machine(name, fallback.machine.as_ref(), first, &commit)?;
            self.require_outbound(name, &commit, next.machine.as_ref())?;
        }
        if fallback.deployed.is_some() {
            next.generation = fallback.generation.checked_add(1).ok_or_else(|| {
                Error::Conflict(format!("App {name} has no remaining generations"))
            })?;
        }
        let (plan, stop_first) = if settings_roll {
            (None, false)
        } else if let Some(previous) = &fallback.deployed {
            let previous_artifacts = self
                .load_workerd_workers(name, previous, CommitOrigin::Recorded, &mut loaded)
                .await?;
            let before = inputs(name, previous, &previous_artifacts)?;
            let previous_classes =
                restore_class_plan(&before, &fallback.class_keys).map_err(Error::Invalid)?;
            // Backfill capabilities from the old Config for pre-Roll Registry records.
            next.sqlite_class_keys
                .extend(previous_classes.sqlite_keys().cloned());
            let classes =
                preflight_class_roll(&after, &fallback.class_keys, Some(&previous_classes))
                    .map_err(Error::Invalid)?;
            let stop_first = incompatible(&before, &previous_classes, &after, &classes);
            (Some(classes), stop_first)
        } else {
            let classes =
                preflight_class_update(&after, &fallback.class_keys).map_err(Error::Invalid)?;
            (Some(classes), false)
        };
        // An Artifact still shared is copied when it is next changed
        // (`change_shared`), so let go of these references.
        drop(loaded);
        let same_block = old.as_ref().is_some_and(|instance| instance.running());
        // One that already died may still hold its databases' leases.
        let needs_handoff = old.is_some() && !migrations.is_empty();
        let mut leases_lapse = None;
        let (repeat, source) = match &change {
            RollChange::Commit(secrets, source) => (
                Some(self.deploy_repeat(&fallback, &next.app, &commit, secrets)),
                source.clone(),
            ),
            RollChange::Settings(_) => (None, None),
        };
        self.reserve_exposure(name, &commit, next.machine.as_ref())?;
        let candidate_generation = next.generation;
        let mut acknowledged = false;
        let mut staged = None;
        let mut failed_migrations = None;
        let result = async {
            self.live_entry(name, |entry| {
                entry.logs.set_scripts(deployed_scripts(entry.deployed.iter().chain([&commit])));
            })?;
            let restored_secrets;
            let secrets = match change {
                RollChange::Commit(secrets, _) => {
                    staged = self.stage_workerd_secrets(&fallback, secrets).await?;
                    secrets
                }
                RollChange::Settings(_) => {
                    restored_secrets = self.load_workerd_secrets(&fallback).await?;
                    &restored_secrets
                }
            };
            let candidate = self.launch_workerd_candidate(
                &next,
                &commit,
                artifacts,
                match plan {
                    Some(plan) => CandidateClasses::Roll { plan, same_block },
                    None => CandidateClasses::SettingsRoll { same_block },
                },
                secrets,
                async {
                    claimed().await?;
                    self.live_entry(name, |_| self.refuse_while_closing())??;
                    if stop_first && let Some(old) = &old {
                        leases_lapse = retire_predecessor(old, needs_handoff).await?;
                        claimed().await?;
                        self.live_entry(name, |_| self.refuse_while_closing())??;
                    }
                    Ok(())
                },
            ).await?;
            let instance = Arc::new(self.own_workerd(candidate.instance, InstancePorts { public: candidate.port, addresses: candidate.addresses }, candidate.ceiling_mb, candidate.version.clone(), 0, tracked.clone()).with_filter(candidate.filter.clone()));
            if let Some(old) = &old {
                if let Err(error) = self.live_entry(name, |entry| {
                    entry.workerd_roll = Some((candidate_generation, old.clone(), instance.clone()));
                }) {
                    instance.stop().await;
                    return Err(error);
                }
                self.changed.notify_one();
            }
            let artifact = commit_default_artifact(name, &commit);
            let mut record = Record {
                port: candidate.port,
                address_blocks: candidate.address_blocks,
                outbound_filter: candidate.filter.is_some(),
                version: Some(candidate.version.clone()),
                artifact: Some(artifact.clone()),
                deployed: Some(commit),
                class_keys: candidate.class_keys,
                sqlite_class_keys: candidate.sqlite_class_keys,
                secret_set: if settings_roll { fallback.secret_set.clone() } else { staged.clone() },
                migration_error: if settings_roll { fallback.migration_error.clone() } else { None },
                ..next
            };
            let mut settings_guard = None;
            let settled = async {
                if settings_roll {
                    settings_guard = Some(self.app_settings.lock().await);
                    let apps = self.apps.lock().unwrap();
                    self.check_budget(&apps, &record.app)?;
                    ceiling_unchanged(self, &apps, name, &record.app, candidate.ceiling_mb)?;
                }
                claimed().await?;
                let mut deleting = self.live_entry(name, |entry| {
                    self.refuse_while_closing()?;
                    Ok::<_, Error>(entry.operators.subscribe())
                })??;
                if !migrations.is_empty() {
                    // The candidate is ready but private. Keep the old record
                    // authoritative and finish handoff before applying SQL.
                    if !stop_first && let Some(old) = &old {
                        leases_lapse = retire_predecessor(old, needs_handoff).await?;
                    }
                    claimed().await?;
                    self.live_entry(name, |_| self.refuse_while_closing())??;
                    instance.require_handoff();
                    let migrated = async {
                        if let Some(lapse) = leases_lapse {
                            wait_for_leases(name, lapse).await;
                        }
                        d1::apply(&instance.operator_path, &migrations, self.d1_migration_timeout).await
                    };
                    let failure = authority.fence("D1 migrations ran", async {
                        tokio::select! {
                            biased;
                            _ = self.bucket.fence().cancelled() => Err(Error::Conflict("organismd no longer holds the Bucket lease".into())),
                            _ = self.cleanup_stop.cancelled() => Err(Error::Conflict("organismd is stopping".into())),
                            _ = deleting.wait_for(|deleting| *deleting) => Err(Error::Conflict(format!("App {name} is being deleted"))),
                            _ = instance.exited() => Err(Error::Conflict(format!("App {name}'s workerd candidate exited during D1 migrations"))),
                            migrated = migrated => Ok(migrated.err().map(|error| format!("{error:#}"))),
                        }
                    }).await?;
                    if let Some(failure) = failure {
                        failed_migrations = Some(failure.clone());
                        if fallback.deployed.is_some() {
                            return Err(Error::Internal(anyhow::anyhow!("{failure}")));
                        }
                        record.migration_error = Some(failure);
                    }
                }
                if changes_settings {
                    // Other Apps could change the budget during readiness or D1
                    // handoff. Hold it stable only from settlement through install.
                    settings_guard = Some(self.app_settings.lock().await);
                    self.check_commit_budget(&record.app)?;
                    let apps = self.apps.lock().unwrap();
                    ceiling_unchanged(self, &apps, name, &record.app, candidate.ceiling_mb)?;
                }
                claimed().await?;
                self.live_entry(name, |_| self.refuse_while_closing())??;
                if !instance.running() {
                    return Err(Error::Conflict(format!("App {name}'s workerd candidate exited before Commit")));
                }
                self.write_record_while(&record, authority, fallback.clone(), async {
                    instance.exited().await;
                    Error::Conflict(format!("App {name}'s workerd candidate exited during Commit"))
                }).await
            }.await;
            if let Err(error) = settled {
                // The candidate's graceful stop can take STOP_TIMEOUT; don't
                // hold up creates, PATCHes, and restarts for it.
                drop(settings_guard);
                instance.stop().await;
                // A migration that outlasts the drain gets the candidate
                // killed: the restored Instance waits for its leases too.
                if let Some(old) = &old && old.retired.is_cancelled() {
                    old.inherit_leases(&instance);
                }
                return Err(error);
            }

            acknowledged = true;
            if let Some(repeat) = repeat && record.migration_error.is_none() {
                self.record_deploy(&fallback, &record, source, repeat);
            }
            // A first Commit keeps its Config even on migration failure. A
            // timeout may have left SQL running: don't publish that child.
            let restart_first = !settings_roll && record.migration_error.is_some();
            let installed = {
                let mut apps = self.apps.lock().unwrap();
                let entry = apps.get_mut(name).expect("Roll lock holds the App");
                // DELETE may be Active; it still sees the acknowledged fields.
                if let Some(old) = entry.workerd.take() {
                    old.retired.cancel();
                }
                entry.app.clone_from(&record.app);
                entry.port = record.port;
                entry.address_blocks.clone_from(&record.address_blocks);
                entry.outbound_filter = record.outbound_filter;
                entry.machine.clone_from(&record.machine);
                entry.generation = record.generation;
                entry.version.clone_from(&record.version);
                entry.artifact.clone_from(&record.artifact);
                entry.deployed.clone_from(&record.deployed);
                entry.class_keys.clone_from(&record.class_keys);
                entry.sqlite_class_keys.clone_from(&record.sqlite_class_keys);
                entry.secret_set.clone_from(&record.secret_set);
                entry.migration_error.clone_from(&record.migration_error);
                entry.exposing = None;
                entry.start_error = None;
                entry.logs.set_scripts(deployed_scripts(&entry.deployed));
                !restart_first && self.install_workerd(entry, &instance)
            };
            drop(settings_guard);
            self.changed.notify_one();
            self.publish_services();
            // Both Instances call through it.
            self.declare_outbound(name).await;
            if let Some(old) = &old {
                if installed && old.running() {
                    self.await_workerd_ingress(name, old).await;
                } else if let Some(tailscale) = &self.tailscale {
                    // Nothing to wait for, but a pass still running may yet
                    // lead Serve to its ports.
                    tailscale.unserved(name, old.port, &old.addresses, Duration::ZERO).await;
                }
                old.stop().await;
                instance.inherit_leases(old);
            }
            // Only the acknowledged generation may restart from here on.
            if fallback.deployed.is_some() {
                self.remove_workerd_generation(name, fallback.generation);
            }
            self.prune_workerd_secrets(&record).await;
            if !installed {
                instance.stop().await;
                if let Some(failure) = &failed_migrations {
                    let restored = self.start_committed_workerd(name, created, 0, Some(&*instance)).await;
                    self.supervise_workerd(name.to_owned(), created, restored.ok());
                    return Err(Error::Internal(anyhow::anyhow!("{failure}")));
                }
                self.supervise_workerd(name.to_owned(), created, None);
                return Err(Error::Conflict(format!("App {name} committed Version {}, but its Instance could not be published", candidate.version)));
            }
            self.supervise_workerd(name.to_owned(), created, Some(instance));
            let done = format!("App {name} committed Version {}", candidate.version);
            claimed().await.map_err(|refused| refused.after(&done, "Commit"))?;
            Ok(Committed { version: candidate.version, artifact })
        }.await;
        if result.is_err() {
            let restart = self
                .apps
                .lock()
                .unwrap()
                .get_mut(name)
                .is_some_and(|entry| {
                    entry.logs.set_scripts(deployed_scripts(&entry.deployed));
                    !acknowledged
                        && entry.generation == fallback.generation
                        && (old.as_ref().is_some_and(|old| old.retired.is_cancelled())
                            || (failed_migrations.is_some() && fallback.deployed.is_some()))
                });
            self.release_exposure(name);
            if !acknowledged {
                self.remove_workerd_generation(name, candidate_generation);
                self.discard_workerd_secrets(&fallback, staged.as_ref())
                    .await;
            }
            if restart {
                // A refused candidate after stop-first must restore the last
                // acknowledged Commit, not run its operations a second time.
                let restored = self
                    .start_committed_workerd(name, created, 0, old.as_deref())
                    .await;
                let recovered = restored.is_ok();
                self.supervise_workerd(name.to_owned(), created, restored.ok());
                if let Some(failure) = &failed_migrations {
                    let outcome = if recovered {
                        "rolled back to the previous Commit"
                    } else {
                        "restoring the previous Commit"
                    };
                    return Err(Error::Internal(anyhow::anyhow!("{failure}; {outcome}")));
                }
            }
        }
        result
    }

    /// Don't spend the share of an App whose DELETE is in flight. It can
    /// return to Live without taking `app_settings` if the tombstone is
    /// refused. Pending means a durable tombstone and completed drain.
    fn check_commit_budget(&self, app: &App) -> Result<(), Error> {
        let apps = self.apps.lock().unwrap();
        let mut charged: Vec<_> = apps
            .values()
            .filter(|entry| entry.app.name != app.name && entry.deletion != Deletion::Pending)
            .map(|entry| &entry.app)
            .collect();
        charged.push(app);
        resources::check(&self.budget, &charged)
            .map_err(|error| Error::Conflict(format!("App {}: {error}", app.name)))
    }

    /// Waits until neither a Service nor the App's machine leads to any port
    /// of `old`, and no public route to its public one.
    async fn await_workerd_ingress(&self, name: &str, old: &WorkerdInstance) {
        const SWAP_TIMEOUT: Duration = Duration::from_secs(10);
        let ports = old.ingress_ports();
        tokio::select! {
            _ = self.bucket.fence().cancelled() => {},
            _ = self.cleanup_stop.cancelled() => {},
            _ = async {
                let (tailscale, public) = tokio::join!(
                    async { match &self.tailscale {
                        Some(tailscale) => tailscale.unserved(name, old.port, &old.addresses, SWAP_TIMEOUT).await,
                        None => true,
                    } },
                    async { match &self.public {
                        Some(public) => public.unserved(name, old.port, SWAP_TIMEOUT).await,
                        None => true,
                    } },
                );
                if !tailscale || !public {
                    eprintln!("organismd: ingress still points to App {name}'s old ports {ports:?} after {SWAP_TIMEOUT:?}; retiring it anyway");
                }
            } => {},
        }
    }

    fn remove_workerd_generation(&self, name: &str, generation: u64) {
        if let Err(error) = self.remove_generation(name, generation) {
            eprintln!(
                "organismd: could not remove App {name}'s retired generation {generation}: {error:#}"
            );
        }
    }
}

/// Refuses a Roll whose automatic memory share moved since its candidate was
/// reserved: the Instance would run with a stale cgroup Ceiling.
fn ceiling_unchanged(
    supervisor: &Supervisor,
    apps: &std::collections::BTreeMap<String, crate::supervisor::Entry>,
    name: &str,
    app: &App,
    reserved_mb: u64,
) -> Result<(), Error> {
    let ceiling = resources::ceiling_mb(
        &supervisor.budget,
        &crate::supervisor::live(apps).collect::<Vec<_>>(),
        app,
    )
    .map_err(Error::Conflict)?;
    if ceiling != reserved_mb {
        return Err(Error::Conflict(format!(
            "App {name}'s memory Ceiling changed during the Roll; retry the update"
        )));
    }
    Ok(())
}

/// Stops the old Instance; before migrations, answers when the leases it
/// died holding lapse, if it did not hand its databases off.
async fn retire_predecessor(
    old: &WorkerdInstance,
    needs_handoff: bool,
) -> Result<Option<Instant>, Error> {
    use anyhow::Context as _;
    old.retired.cancel();
    if needs_handoff {
        old.finish_handoff()
            .await
            .context(
                "the old Instance could not be confirmed stopped, so no D1 migration ran; deploy again",
            )
            .map_err(Error::Internal)
    } else {
        old.stop().await;
        Ok(None)
    }
}

/// workerd refuses a database whose dead owner's lease still holds.
async fn wait_for_leases(name: &str, lapse: Instant) {
    let left = lapse.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return;
    }
    eprintln!(
        "organismd: App {name}'s old Instance died without handing off its databases; waiting {}s for its leases to lapse before the D1 migrations",
        left.as_secs() + 1
    );
    tokio::time::sleep(left).await;
}

fn inputs<'a>(
    name: &'a str,
    commit: &'a Deployed,
    artifacts: &'a [Arc<Artifact>],
) -> Result<Vec<WorkerInput<'a>>, Error> {
    Ok(workerd_worker_scripts(name, commit)?
        .into_iter()
        .zip(artifacts)
        .map(|(script, artifact)| WorkerInput { script, artifact })
        .collect())
}

fn incompatible(
    before: &[WorkerInput<'_>],
    previous: &ClassPlan,
    after: &[WorkerInput<'_>],
    next: &ClassPlan,
) -> bool {
    let previous_names: BTreeSet<_> = before.iter().map(|worker| worker.script).collect();
    let next_names: BTreeSet<_> = after.iter().map(|worker| worker.script).collect();
    // The protocol has no service rename declaration. A simultaneous removal
    // and addition can represent one; additions or removals alone can overlap.
    (!previous_names.is_subset(&next_names) && !next_names.is_subset(&previous_names)) || {
        // Each key has one holder, which class resolution makes sure of.
        let holders: HashMap<_, _> = (next.assignments.iter())
            .map(|(class, key)| (key, class))
            .collect();
        (previous.assignments.iter())
            .any(|(old, key)| holders.get(key).is_some_and(|new| *new != old))
    }
}
