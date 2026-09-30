//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.

use std::collections::HashSet;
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

        let artifact = self.load_artifact(id).await?;
        // celld deploy writes to the bucket, so it is killed the moment the
        // Bucket lease's fence fires.
        let version = lease::guard(self.bucket.fence(), self.deploy(name, &artifact))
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

    /// Materializes the Artifact into a project directory of its own, runs
    /// `celld deploy` on it, and removes it again.
    async fn deploy(&self, name: &str, artifact: &Artifact) -> anyhow::Result<String> {
        let commits = self.app_dir(name).join("commits");
        std::fs::create_dir_all(&commits)
            .with_context(|| format!("create {}", commits.display()))?;
        // Removed on drop too, should this future be dropped midway.
        let project = tempfile::TempDir::new_in(&commits)
            .with_context(|| format!("create a project directory in {}", commits.display()))?;
        let deployed = async {
            artifact.materialize(name, project.path())?;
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
