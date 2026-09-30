//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use serde::Deserialize;
use serde_json::Value;

use super::{Error, Supervisor};
use crate::artifact::{self, Artifact};
use crate::celld::log_line;
use crate::lease;
use crate::registry::Record;
use crate::secrets;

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

/// The Deployment celld serves for an App.
struct Served {
    version: String,
    /// The ids of the App tokens it carries.
    tokens: Vec<String>,
}

/// Collects the id of every App token anywhere in `value`, such as a
/// manifest's `plain_text` bindings.
fn collect_tokens(value: &Value, tokens: &mut Vec<String>) {
    match value {
        Value::String(text) if secrets::well_formed(text) => {
            if let Some((id, _)) = text.split_once('.') {
                tokens.push(id.to_string());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_tokens(item, tokens)),
        Value::Object(fields) => fields
            .values()
            .for_each(|field| collect_tokens(field, tokens)),
        _ => {}
    }
}

/// How long a Commit waits for every Node to serve the new Version. A first
/// Commit includes the Nodes noticing their first Deployment and starting it.
const CONVERGE_TIMEOUT: Duration = Duration::from_secs(90);
const CONVERGE_POLL: Duration = Duration::from_millis(500);

impl Supervisor {
    /// Stores the Artifact content-addressed in the bucket and returns its id.
    pub async fn stage(&self, artifact: Artifact) -> Result<String, Error> {
        artifact.validate().map_err(Error::Invalid)?;
        self.check_assets(&artifact).await?;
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
    /// adds the broker's URL and the token as the vars it names. Once every
    /// Node serves the new Version, the tokens earlier Commits issued are
    /// revoked. All of it runs under the App's Commit lock, so no other
    /// Commit or cleanup interleaves; a Commit that fails revokes nothing,
    /// because its Deployment may be live.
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
        self.check_container_memory(name, &artifact)?;
        let mut vars = vars.clone();
        if let Some(secrets) = secrets {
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
        }
        let artifact = artifact.with_vars(&vars).map_err(Error::Invalid)?;
        // celld deploy writes to the bucket, so it is killed the moment the
        // Bucket lease's fence fires.
        let version = lease::guard(self.bucket.fence(), self.deploy(name, &artifact))
            .await
            .with_context(|| format!("Commit Artifact {id} to App {name}"))
            .map_err(Error::Internal)?;

        // The Deployment is the App's now, whether or not every Node adopts it.
        // A record that can't be written fails the Commit: the Deployment
        // is live regardless, so nothing is revoked, and a restarted daemon
        // adopts the Version celld serves.
        let record = self.live_entry(name, |entry| {
            entry.version = Some(version.clone());
            entry.record()
        })?;
        let recorded = self.registry.put(&record).await;
        self.converge(name, &version).await?;
        recorded
            .with_context(|| format!("record Version {version} of App {name} in the Registry"))
            .map_err(Error::Internal)?;
        let revoke_pending = self.revoke_superseded_tokens(name).await.is_err();
        Ok(Committed {
            version,
            revoke_pending,
        })
    }

    /// Revokes the App tokens Commits issued for Deployments the App no
    /// longer serves, and returns how many it revoked. Runs under the App's
    /// Commit lock.
    pub async fn clean_up_tokens(&self, name: &str) -> Result<usize, Error> {
        let lock = self.live_entry(name, |entry| entry.commit.clone())?;
        let _committing = lock.lock().await;
        self.live_entry(name, |_| ())?;
        if !self.secrets.configured() {
            // Refused the same way every other broker route is.
            self.broker_lock(name).await?;
        }
        self.revoke_superseded_tokens(name).await
    }

    /// Revokes every Commit-issued token of the App except those the
    /// Deployment celld serves carries. Which Deployment that is comes from
    /// celld's own pointer in the Prefix, never from organismd's records, so
    /// an interrupted Commit can't make a live token look superseded; every
    /// Node must serve it first, so none still runs an older one. Anything
    /// unknown (a pointer or manifest that can't be read) revokes nothing.
    /// Callers hold the App's Commit lock.
    async fn revoke_superseded_tokens(&self, name: &str) -> Result<usize, Error> {
        if !self.secrets.configured() {
            return Ok(0);
        }
        let served = self
            .served_deployment(name)
            .await
            .map_err(|error| self.revocation_failed(name, error))?;
        let keep = match served {
            None => Vec::new(),
            Some(served) => {
                self.converge(name, &served.version).await?;
                served.tokens
            }
        };
        let held = self.secrets.lock(name).await;
        self.live_entry(name, |_| ())?;
        self.secrets
            .revoke_managed_but(&held, name, &keep)
            .await
            .map_err(|error| self.revocation_failed(name, error))
    }

    fn revocation_failed(&self, name: &str, error: anyhow::Error) -> Error {
        log_line(
            true,
            &format!("[{name}]"),
            &format!("organism: could not revoke superseded App tokens: {error:#}"),
        );
        Error::Internal(error)
    }

    /// The Deployment celld serves for the App, from `deploy/current.json`
    /// in its Prefix, with the ids of the App tokens its manifest carries;
    /// `None` when it serves none yet.
    async fn served_deployment(&self, name: &str) -> anyhow::Result<Option<Served>> {
        let Some(pointer) = self
            .bucket
            .get(&format!("{name}/deploy/current.json"))
            .await?
        else {
            return Ok(None);
        };
        let pointer: Value = serde_json::from_slice(&pointer)
            .with_context(|| format!("read App {name}'s deploy pointer"))?;
        let (Some(version), Some(prefix)) =
            (pointer["version"].as_str(), pointer["prefix"].as_str())
        else {
            anyhow::bail!("App {name}'s deploy pointer names no Version and prefix");
        };
        let manifest = self
            .bucket
            .get(&format!("{name}/{prefix}/manifest.json"))
            .await?
            .with_context(|| format!("App {name}'s served Deployment has no manifest"))?;
        let manifest: Value = serde_json::from_slice(&manifest)
            .with_context(|| format!("read App {name}'s served manifest"))?;
        let mut tokens = Vec::new();
        collect_tokens(&manifest, &mut tokens);
        Ok(Some(Served {
            version: version.to_string(),
            tokens,
        }))
    }

    /// Sets `record`'s Version to the one celld serves, rewriting the record
    /// when they differ. A pointer that can't be read leaves it as it was.
    pub(super) async fn adopt_served_version(&self, record: &mut Record) {
        let name = record.app.name.clone();
        let served = match self.served_deployment(&name).await {
            Ok(served) => served.map(|served| served.version),
            Err(error) => {
                eprintln!("organismd: could not read the Deployment App {name} serves: {error:#}");
                return;
            }
        };
        if served.is_none() || served == record.version {
            return;
        }
        eprintln!(
            "organismd: App {name} serves Version {}, not its recorded {}; adopting it",
            served.as_deref().unwrap_or("-"),
            record.version.as_deref().unwrap_or("-"),
        );
        record.version = served;
        if let Err(error) = self.registry.put(record).await {
            eprintln!("organismd: could not record App {name}'s served Version: {error:#}");
        }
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
            self.write_assets(artifact, project.path()).await?;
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
