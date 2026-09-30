//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! each Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.
//! The Primary Worker's Artifact names the Co-hosted Workers it binds as
//! services; each is deployed under its own script name before the Primary
//! Worker, whose deploy selects the App's Deployment.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use super::{Error, Supervisor};
use crate::artifact::{self, Artifact};
use crate::celld::log_line;
use crate::lease;

/// How long a Commit waits for every Node to serve the new Version. A first
/// Commit includes the Nodes noticing their first Deployment and starting it.
const CONVERGE_TIMEOUT: Duration = Duration::from_secs(90);
const CONVERGE_POLL: Duration = Duration::from_millis(500);

impl Supervisor {
    /// Stores the Artifact content-addressed in the bucket and returns its id.
    pub async fn stage(&self, artifact: Artifact) -> Result<String, Error> {
        artifact.validate().map_err(Error::Invalid)?;
        let id = artifact.id();
        let bytes = serde_json::to_vec(&artifact).context("encode the Artifact");
        let stored = async { self.bucket.put(&artifact::key(&id), bytes?).await }
            .await
            .with_context(|| format!("store Artifact {id}"));
        stored.map_err(Error::Internal)?;
        Ok(id)
    }

    /// Deploys the staged Artifact `id` as the App's new Deployment and
    /// returns its Version once every Node serves it.
    pub async fn commit(&self, name: &str, id: &str) -> Result<String, Error> {
        let lock = self.live_entry(name, |entry| entry.commit.clone())?;
        let _committing = lock.lock().await;
        // The App may have gone while this Commit waited for another.
        self.live_entry(name, |_| ())?;

        let workers = self.load_workers(name, id).await?;
        // celld deploy writes to the bucket, so it is killed the moment the
        // Bucket lease's fence fires.
        let version = lease::guard(self.bucket.fence(), self.deploy(name, &workers))
            .await
            .with_context(|| format!("Commit Artifact {id} to App {name}"))
            .map_err(Error::Internal)?;

        // The Deployment is the App's now, whether or not every Node adopts it.
        let record = self.live_entry(name, |entry| {
            entry.version = Some(version.clone());
            entry.record()
        })?;
        if let Err(error) = self.registry.put(&record).await {
            log_line(
                true,
                &format!("[{name}]"),
                &format!("organism: could not record Version {version} in the Registry: {error:#}"),
            );
        }
        self.converge(name, &version).await?;
        Ok(version)
    }

    /// Deploys each Worker in order and returns the last one's Version,
    /// which is the Primary Worker's. Each `celld deploy` also points the
    /// Fleet at the Worker it deployed, so the Primary Worker goes last.
    async fn deploy(&self, name: &str, workers: &[(String, Artifact)]) -> anyhow::Result<String> {
        let mut version = String::new();
        for (script, artifact) in workers {
            version = self
                .deploy_worker(name, script, artifact)
                .await
                .with_context(|| format!("deploy Worker {script}"))?;
        }
        Ok(version)
    }

    /// Materializes the Artifact as `script` into a project directory of its
    /// own, runs `celld deploy` on it, and removes it again.
    async fn deploy_worker(
        &self,
        name: &str,
        script: &str,
        artifact: &Artifact,
    ) -> anyhow::Result<String> {
        let commits = self.app_dir(name).join("commits");
        std::fs::create_dir_all(&commits)
            .with_context(|| format!("create {}", commits.display()))?;
        // Removed on drop too, should this future be dropped midway.
        let project = tempfile::TempDir::new_in(&commits)
            .with_context(|| format!("create a project directory in {}", commits.display()))?;
        let deployed = async {
            artifact.materialize(script, project.path())?;
            self.celld
                .deploy(project.path(), &format!("{}/{name}", self.bucket_name))
                .await
        }
        .await;
        let path = project.path().to_path_buf();
        if let Err(error) = project.close() {
            log_line(
                true,
                &format!("[{name}]"),
                &format!("organism: could not remove {}: {error}", path.display()),
            );
        }
        deployed
    }

    /// The Workers one Commit deploys, in deploy order: every Co-hosted
    /// Worker reachable from Artifact `id` through `cohosted`, each under its
    /// script name, then the Primary Worker under the App's name.
    async fn load_workers(&self, name: &str, id: &str) -> Result<Vec<(String, Artifact)>, Error> {
        let primary = self.load_artifact(id).await?;
        let mut scripts = BTreeMap::new();
        let mut pending: VecDeque<_> = primary.cohosted.clone().into_iter().collect();
        let mut workers = Vec::new();
        while let Some((script, cohosted)) = pending.pop_front() {
            if script == name {
                return Err(Error::Invalid(format!(
                    "Co-hosted Worker {script} has the App's name, which its Primary Worker is deployed under"
                )));
            }
            match scripts.get(&script) {
                Some(seen) if *seen == cohosted => continue,
                Some(seen) => {
                    return Err(Error::Invalid(format!(
                        "Co-hosted Worker {script} is bound as two different Artifacts, {seen} and {cohosted}"
                    )));
                }
                None => {}
            }
            let artifact = self.load_artifact(&cohosted).await?;
            pending.extend(artifact.cohosted.clone());
            scripts.insert(script.clone(), cohosted);
            workers.push((script, artifact));
        }
        workers.push((name.to_string(), primary));
        Ok(workers)
    }

    async fn load_artifact(&self, id: &str) -> Result<Artifact, Error> {
        let not_staged = || Error::NotFound(format!("Artifact {id} is not staged"));
        if !artifact::valid_id(id) {
            return Err(not_staged());
        }
        let bytes = self
            .bucket
            .get(&artifact::key(id))
            .await
            .with_context(|| format!("read Artifact {id}"))
            .map_err(Error::Internal)?
            .ok_or_else(not_staged)?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("decode Artifact {id}"))
            .map_err(Error::Internal)
    }

    /// Reloads the App's Nodes until each reports `version` and is healthy.
    /// The Node set is read afresh each round, so a Node moved to a new port
    /// meanwhile is reloaded too.
    async fn converge(&self, name: &str, version: &str) -> Result<(), Error> {
        let deadline = Instant::now() + CONVERGE_TIMEOUT;
        let mut adopted = HashSet::new();
        loop {
            let nodes = self.live_entry(name, |entry| entry.nodes.clone())?;
            let checks = nodes.iter().map(|node| {
                let adopted = adopted.contains(&node.pid);
                async move {
                    if !node.running() {
                        return Err(format!("Node {} has exited", node.name));
                    }
                    if !adopted {
                        match node.reload().await {
                            Ok(served) if served == version => {}
                            Ok(served) => {
                                return Err(format!("Node {} serves Version {served}", node.name));
                            }
                            Err(error) => return Err(format!("Node {}: {error:#}", node.name)),
                        }
                    }
                    // Adopted from here on, even if not yet healthy.
                    let healthy = node.check_health().await;
                    Ok::<_, String>((node.pid, healthy, node.name.clone()))
                }
            });
            let mut pending = Vec::new();
            for result in futures::future::join_all(checks).await {
                match result {
                    Ok((pid, healthy, node)) => {
                        adopted.insert(pid);
                        if !healthy {
                            pending.push(format!(
                                "Node {node} serves Version {version} but is not healthy"
                            ));
                        }
                    }
                    Err(reason) => pending.push(reason),
                }
            }
            if pending.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Internal(anyhow!(
                    "App {name} deployed Version {version}, but not every Node serves it after {}s: {}",
                    CONVERGE_TIMEOUT.as_secs(),
                    pending.join("; ")
                )));
            }
            tokio::time::sleep(CONVERGE_POLL).await;
        }
    }

    /// Runs `read` on the App's entry, failing when the App doesn't exist or
    /// is being deleted.
    pub(super) fn live_entry<T>(
        &self,
        name: &str,
        read: impl FnOnce(&mut super::Entry) -> T,
    ) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        let entry = apps
            .get_mut(name)
            .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
        if entry.deleting {
            return Err(Error::Conflict(format!("App {name} is being deleted")));
        }
        Ok(read(entry))
    }
}
