//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use serde::Deserialize;

use super::{Error, Supervisor};
use crate::artifact::{self, Artifact};
use crate::celld::log_line;
use crate::lease;

/// A Commit's request for an App token: the vars the broker's URL and the
/// token go in.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitSecrets {
    pub url_var: String,
    pub token_var: String,
}

/// A Commit's outcome.
pub struct Committed {
    pub version: String,
    /// Revoking superseded App tokens failed; `POST
    /// /apps/{name}/tokens/cleanup` retries it.
    pub revoke_pending: bool,
}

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

    /// Deploys the staged Artifact `id`, with `vars` added to its own, as the
    /// App's new Deployment and returns its Version once every Node serves
    /// it.
    ///
    /// With `secrets`, the Commit issues an App token for the Deployment and
    /// adds the broker's URL and the token as the vars it names. The token is
    /// recorded with the Version, and once every Node serves that Version
    /// the tokens earlier Commits issued are revoked. All of it runs under
    /// the App's Commit lock, so no other Commit or cleanup interleaves; a
    /// Commit that fails revokes nothing, because its Deployment may be live.
    pub async fn commit(
        &self,
        name: &str,
        id: &str,
        vars: &BTreeMap<String, String>,
        secrets: Option<&CommitSecrets>,
    ) -> Result<Committed, Error> {
        let lock = self.live_entry(name, |entry| entry.commit.clone())?;
        let _committing = lock.lock().await;
        // The App may have gone while this Commit waited for another.
        self.live_entry(name, |_| ())?;

        let artifact = self.load_artifact(id).await?;
        let mut vars = vars.clone();
        let token = match secrets {
            None => None,
            Some(secrets) => {
                for var in [&secrets.url_var, &secrets.token_var] {
                    if vars.contains_key(var) || secrets.url_var == secrets.token_var {
                        return Err(Error::Invalid(format!(
                            "secrets: the var {var} is set twice"
                        )));
                    }
                }
                let held = self.broker_lock(name).await?;
                self.live_entry(name, |_| ())?;
                let issued = self
                    .secrets
                    .issue(&held, name, true)
                    .await
                    .map_err(Error::Internal)?;
                let url = issued.url.ok_or_else(|| {
                    Error::Conflict("the secret broker has no URL to hand out".to_string())
                })?;
                vars.insert(secrets.url_var.clone(), url);
                vars.insert(secrets.token_var.clone(), issued.token);
                Some(issued.id)
            }
        };
        let artifact = artifact.with_vars(&vars).map_err(Error::Invalid)?;
        // celld deploy writes to the bucket, so it is killed the moment the
        // Bucket lease's fence fires.
        let version = lease::guard(self.bucket.fence(), self.deploy(name, &artifact))
            .await
            .with_context(|| format!("Commit Artifact {id} to App {name}"))
            .map_err(Error::Internal)?;

        // The Deployment is the App's now, whether or not every Node adopts it.
        let record = self.live_entry(name, |entry| {
            entry.version = Some(version.clone());
            entry.token = token.clone();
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
        let revoke_pending = self
            .revoke_superseded_tokens(name, token.as_deref())
            .await
            .is_err();
        Ok(Committed {
            version,
            revoke_pending,
        })
    }

    /// Revokes the App tokens Commits issued for Deployments the App no
    /// longer serves, once every Node serves the Version of its last Commit,
    /// and returns how many it revoked. Runs under the App's Commit lock.
    pub async fn clean_up_tokens(&self, name: &str) -> Result<usize, Error> {
        let lock = self.live_entry(name, |entry| entry.commit.clone())?;
        let _committing = lock.lock().await;
        let (version, token) =
            self.live_entry(name, |entry| (entry.version.clone(), entry.token.clone()))?;
        if !self.secrets.configured() {
            // Refused the same way every other broker route is.
            self.broker_lock(name).await?;
        }
        if let Some(version) = &version {
            self.converge(name, version).await?;
        }
        self.revoke_superseded_tokens(name, token.as_deref()).await
    }

    /// Revokes every Commit-issued token of the App except `keep`, the one
    /// its served Version carries. Callers hold the App's Commit lock and
    /// have seen every Node serve that Version.
    async fn revoke_superseded_tokens(
        &self,
        name: &str,
        keep: Option<&str>,
    ) -> Result<usize, Error> {
        if !self.secrets.configured() {
            return Ok(0);
        }
        let held = self.secrets.lock(name).await;
        self.live_entry(name, |_| ())?;
        self.secrets
            .revoke_managed_but(&held, name, keep)
            .await
            .map_err(|error| {
                log_line(
                    true,
                    &format!("[{name}]"),
                    &format!("organism: could not revoke superseded App tokens: {error:#}"),
                );
                Error::Internal(error)
            })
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
