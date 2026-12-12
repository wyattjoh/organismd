//! Start the first App Config or Commit its replacement in the other workerd Slot.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::candidate::CandidateClasses;
use super::d1;
use super::{
    Committed, Error, Supervisor, check_incarnation, commit_default_artifact, deployed_scripts,
    workerd_worker_scripts,
};
use crate::artifact::Artifact;
use crate::registry::{Deployed, Record};
use crate::secrets::commit_sets::SecretBindings;
use crate::state::{self, Claim};
use crate::workerd::config::{ClassPlan, WorkerInput, preflight_class_update, restore_class_plan};

impl Supervisor {
    /// The caller owns the App's Roll lock. Keep the old generation and the
    /// old ingress in place until the candidate passes readiness and CAS.
    pub(super) async fn commit_workerd(
        self: &Arc<Self>,
        name: &str,
        created: u64,
        commit: Deployed,
        secrets: &SecretBindings,
        claim: Option<&Claim>,
    ) -> Result<Committed, Error> {
        let (fallback, old, tracked) = self.live_entry(name, |entry| {
            self.refuse_while_closing()?;
            check_incarnation(name, created, entry.created)?;
            Ok((
                entry.record(),
                entry.workerd.clone(),
                self.workerd_tasks.subscribe(),
            ))
        })??;
        let claimed = || state::check_for(claim, name, fallback.managed_by.as_ref());
        claimed().await?;
        self.finish_repair(name).await?;
        let artifacts = self.load_workerd_workers(name, &commit).await?;
        let after = inputs(name, &commit, &artifacts)?;
        let migrations = d1::plan(&after)?;
        let classes =
            preflight_class_update(&after, &fallback.class_keys).map_err(Error::Invalid)?;
        let mut next = fallback.clone();
        let stop_first = if let Some(previous) = &fallback.deployed {
            let previous_artifacts = self.load_workerd_workers(name, previous).await?;
            let before = inputs(name, previous, &previous_artifacts)?;
            let previous_classes =
                restore_class_plan(&before, &fallback.class_keys).map_err(Error::Invalid)?;
            next.generation = fallback.generation.checked_add(1).ok_or_else(|| {
                Error::Conflict(format!("App {name} has no remaining generations"))
            })?;
            // Backfill capabilities from the old Config for pre-Roll Registry records.
            next.sqlite_class_keys
                .extend(previous_classes.sqlite_keys().cloned());
            incompatible(&before, &previous_classes, &after, &classes)
        } else {
            false
        };
        let same_block = old.as_ref().is_some_and(|node| node.running());
        self.reserve_exposure(name, &commit)?;
        let candidate_generation = next.generation;
        let mut acknowledged = false;
        let mut staged = None;
        let mut failed_migrations = None;
        let result = async {
            self.live_entry(name, |entry| {
                entry.logs.set_scripts(deployed_scripts(entry.deployed.iter().chain([&commit])));
            })?;
            staged = self.stage_workerd_secrets(&fallback, secrets).await?;
            let candidate = self.launch_workerd_candidate(
                &next,
                &commit,
                artifacts,
                CandidateClasses::Roll { plan: classes, same_block },
                secrets,
                async {
                    claimed().await?;
                    self.live_entry(name, |_| self.refuse_while_closing())??;
                    if stop_first && let Some(old) = &old {
                        old.retired.cancel();
                        old.stop().await;
                        claimed().await?;
                        self.live_entry(name, |_| self.refuse_while_closing())??;
                    }
                    Ok(())
                },
            ).await?;
            let node = Arc::new(self.own_workerd(candidate.instance, candidate.port, 0, tracked.clone()));
            let artifact = commit_default_artifact(name, &commit);
            let mut record = Record {
                port: candidate.port,
                version: Some(candidate.version.clone()),
                artifact: Some(artifact.clone()),
                deployed: Some(commit),
                class_keys: candidate.class_keys,
                sqlite_class_keys: candidate.sqlite_class_keys,
                secret_set: staged.clone(),
                migration_error: None,
                ..next
            };
            let settled = async {
                claimed().await?;
                let mut deleting = self.live_entry(name, |entry| {
                    self.refuse_while_closing()?;
                    Ok::<_, Error>(entry.operators.subscribe())
                })??;
                if !migrations.is_empty() {
                    // Do not let the old code and the new schema coexist. The
                    // candidate is ready but private; the old record stays
                    // authoritative until migrations finish and the CAS lands.
                    if let Some(old) = &old {
                        old.retired.cancel();
                        old.stop().await;
                    }
                    claimed().await?;
                    self.live_entry(name, |_| self.refuse_while_closing())??;
                    node.require_handoff();
                    let failure = state::fence(claim, "D1 migrations ran", async {
                        tokio::select! {
                            biased;
                            _ = self.bucket.fence().cancelled() => Err(Error::Conflict("organismd no longer holds the Bucket lease".into())),
                            _ = self.cleanup_stop.cancelled() => Err(Error::Conflict("organismd is stopping".into())),
                            _ = deleting.wait_for(|deleting| *deleting) => Err(Error::Conflict(format!("App {name} is being deleted"))),
                            _ = node.exited() => Err(Error::Conflict(format!("App {name}'s workerd candidate exited during D1 migrations"))),
                            migrated = d1::apply(&node.operator_path, &migrations, self.d1_migration_timeout) => Ok(migrated.err().map(|error| format!("{error:#}"))),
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
                claimed().await?;
                self.live_entry(name, |_| self.refuse_while_closing())??;
                if !node.running() {
                    return Err(Error::Conflict(format!("App {name}'s workerd candidate exited before Commit")));
                }
                self.write_record_while(&record, claim, fallback.clone(), async {
                    node.exited().await;
                    Error::Conflict(format!("App {name}'s workerd candidate exited during Commit"))
                }).await
            }.await;
            if let Err(error) = settled {
                node.stop().await;
                return Err(error);
            }

            acknowledged = true;
            let installed = {
                let mut apps = self.apps.lock().unwrap();
                let entry = apps.get_mut(name).expect("Roll lock holds the App");
                // DELETE may be Active; it still sees the acknowledged fields.
                if let Some(old) = entry.workerd.take() {
                    old.retired.cancel();
                }
                entry.port = record.port;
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
                self.install_workerd(entry, &node)
            };
            self.changed.notify_one();
            self.publish_services();
            if let Some(old) = &old {
                if installed && old.running() {
                    self.await_workerd_ingress(name, old.port).await;
                }
                old.stop().await;
            }
            // Only the acknowledged generation may restart from here on.
            if fallback.deployed.is_some() {
                self.remove_workerd_generation(name, fallback.generation);
            }
            self.prune_workerd_secrets(&record).await;
            if !installed {
                node.stop().await;
                self.supervise_workerd(name.to_owned(), created, None);
                return Err(Error::Conflict(format!("App {name} committed Version {}, but its Instance could not be published", candidate.version)));
            }
            self.supervise_workerd(name.to_owned(), created, Some(node));
            claimed().await.map_err(|refused| refused.map_conflict(|why| format!(
                "App {name} committed Version {}, but the Commit's Stack lease was lost before it finished: {why}", candidate.version
            )))?;
            if let Some(failure) = &failed_migrations {
                return Err(Error::Internal(anyhow::anyhow!("{failure}")));
            }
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
                let restored = self.start_committed_workerd(name, created, 0).await;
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

    async fn await_workerd_ingress(&self, name: &str, port: u16) {
        const SWAP_TIMEOUT: Duration = Duration::from_secs(10);
        tokio::select! {
            _ = self.bucket.fence().cancelled() => {},
            _ = self.cleanup_stop.cancelled() => {},
            _ = async {
                let (tailscale, public) = tokio::join!(
                    async { match &self.tailscale {
                        Some(tailscale) => tailscale.unserved(port, SWAP_TIMEOUT).await,
                        None => true,
                    } },
                    async { match &self.public {
                        Some(public) => public.unserved(name, port, SWAP_TIMEOUT).await,
                        None => true,
                    } },
                );
                if !tailscale || !public {
                    eprintln!("organismd: ingress still points to App {name}'s old port {port} after {SWAP_TIMEOUT:?}; retiring it anyway");
                }
            } => {},
        }
    }

    fn remove_workerd_generation(&self, name: &str, generation: u64) {
        if let Err(error) = crate::supervisor::remove_dir(&self.node_dir(name, generation)) {
            eprintln!(
                "organismd: could not remove App {name}'s retired generation {generation}: {error:#}"
            );
        }
    }
}

fn inputs<'a>(
    name: &'a str,
    commit: &'a Deployed,
    artifacts: &'a [Artifact],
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
    (!previous_names.is_subset(&next_names) && !next_names.is_subset(&previous_names))
        || previous.assignments.iter().any(|(old, key)| {
            next.assignments
                .iter()
                .any(|(new, next_key)| old != new && key == next_key)
        })
}
