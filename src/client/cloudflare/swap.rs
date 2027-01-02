//! Deploying the copier in the Worker's place, and the recorded versions again.
//!
//! All of the restoring is here. It happens once the deployment of the copier may have reached
//! Cloudflare, however what ran on it ended.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{anyhow, bail};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::api::{Api, Error};
use super::{is_copier, plain};
use crate::client::objects::quoted;

/// How long deploying the recorded versions is tried for.
const RESTORE: Duration = Duration::from_secs(60);

/// How long each request of a restore has.
const REQUEST: Duration = Duration::from_secs(15);

/// How long asking what is live has. A restore waits for it before it deploys.
const LOOK: Duration = Duration::from_secs(5);

/// How long after an unanswered swap it may still take effect.
const LATE: Duration = Duration::from_secs(5);

/// One version of a deployment, and its share of the traffic.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Share {
    pub version_id: String,
    pub percentage: f64,
}

/// What others deployed while the copier was in the Worker's place.
#[derive(Default)]
pub struct Meanwhile {
    /// The versions that restoring replaced.
    pub replaced: BTreeSet<String>,
    /// The versions that were seen live and left alone.
    pub left: BTreeSet<String>,
}

impl Meanwhile {
    /// Notes what `live` has besides the copier's version `ours`.
    fn replaces(&mut self, live: &[Share], ours: &str) {
        let others = live.iter().filter(|share| share.version_id != ours);
        self.replaced
            .extend(others.map(|share| share.version_id.clone()));
    }
}

/// The deployments of one Worker.
pub struct Deployments<'a> {
    pub api: &'a Api,
    pub worker: &'a str,
}

/// How the Worker was left.
pub enum Restored {
    /// The recorded versions are live, or nothing was ever deployed.
    Back,
    /// Somebody else deployed meanwhile, and that stays.
    Others,
    /// Why the recorded versions aren't known to be live.
    Failed(String),
}

/// Whether the copier's deployment may have taken effect.
#[derive(Clone, Copy)]
enum Swap {
    NotSent,
    Unanswered,
    Refused,
    Answered,
}

pub fn same(one: &[Share], other: &[Share]) -> bool {
    one.len() == other.len() && one.iter().all(|share| other.contains(share))
}

/// Whether `version` has any of the traffic.
pub fn among(shares: &[Share], version: &str) -> bool {
    shares.iter().any(|share| share.version_id == version)
}

fn body(shares: &[Share]) -> Value {
    json!({
        "strategy": "percentage",
        "versions": shares,
        "code_update_strategy": { "mode": "immediate" },
    })
}

impl Deployments<'_> {
    fn path(&self) -> String {
        format!("workers/scripts/{}/deployments", self.worker)
    }

    /// The versions that are live.
    pub async fn live(&self) -> anyhow::Result<Vec<Share>> {
        let answer = self.api.send(Method::GET, &self.path(), None, LOOK).await?;
        let versions = answer.result["deployments"][0]["versions"].clone();
        let shares: Vec<Share> = serde_json::from_value(versions).unwrap_or_default();
        if shares.is_empty() {
            bail!("Worker {} has no deployment", self.worker);
        }
        Ok(shares)
    }

    /// The settings of one version.
    pub async fn version(&self, id: &str) -> anyhow::Result<Value> {
        if !plain(id) {
            bail!("{id:?} is no version ID");
        }
        let path = format!("workers/workers/{}/versions/{id}", self.worker);
        Ok(self.api.get(&path).await?)
    }

    async fn deploy(&self, path: &str, shares: &[Share]) -> Result<(), Error> {
        let body = body(shares);
        self.api
            .send(Method::POST, path, Some(&body), REQUEST)
            .await?;
        Ok(())
    }

    /// Deploys even over a newer version's secrets, which Cloudflare refuses otherwise.
    fn forced(&self) -> String {
        format!("{}?force=true", self.path())
    }

    /// The command that deploys `recorded` again, for when this command can't.
    pub fn by_hand(&self, recorded: &[Share]) -> String {
        let url = self.api.url(&self.forced());
        format!(
            "curl -X POST {} -H \"Authorization: Bearer $CLOUDFLARE_API_TOKEN\" \
             -H 'Content-Type: application/json' -d {}",
            quoted(url.as_ref()),
            quoted(body(recorded).to_string().as_ref())
        )
    }

    /// Runs `work` while the version `ours` has all the traffic, unless `interrupted`, then
    /// deploys `recorded` again. Nothing stops the restore.
    pub async fn swapped<T>(
        &self,
        recorded: &[Share],
        ours: &str,
        interrupted: impl Future<Output = ()>,
        work: impl Future<Output = anyhow::Result<T>>,
        meanwhile: &mut Meanwhile,
    ) -> (anyhow::Result<T>, Restored) {
        let copier = [Share {
            version_id: ours.to_owned(),
            percentage: 100.0,
        }];
        let mut swap = Swap::NotSent;
        let result = tokio::select! {
            // So that nothing is sent after an interrupt.
            biased;
            () = interrupted => Err(anyhow!("interrupted")),
            result = async {
                swap = Swap::Unanswered;
                if let Err(error) = self.deploy(&self.forced(), &copier).await {
                    match error {
                        Error::NotSent(_) => swap = Swap::NotSent,
                        Error::Refused(_) => swap = Swap::Refused,
                        Error::Unanswered(_) => {}
                    }
                    return Err(error.into());
                }
                swap = Swap::Answered;
                work.await
            } => result,
        };
        let restored = match swap {
            Swap::NotSent => Restored::Back,
            Swap::Answered => self.restore(recorded, ours, meanwhile).await,
            Swap::Refused => self.unless_live(recorded, ours, meanwhile).await,
            Swap::Unanswered => match self.restore(recorded, ours, meanwhile).await {
                Restored::Back => {
                    sleep(LATE).await;
                    self.unless_live(recorded, ours, meanwhile).await
                }
                restored => restored,
            },
        };
        (result, restored)
    }

    /// Restores, unless `recorded` is what is live.
    async fn unless_live(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
    ) -> Restored {
        match self.look().await {
            Ok(live) if same(&live, recorded) => Restored::Back,
            _ => self.restore(recorded, ours, meanwhile).await,
        }
    }

    /// The live versions, asked for a few times.
    pub async fn look(&self) -> anyhow::Result<Vec<Share>> {
        let mut live = self.live().await;
        for _ in 0..2 {
            if live.is_ok() {
                break;
            }
            sleep(Duration::from_secs(1)).await;
            live = self.live().await;
        }
        live
    }

    /// The first of `live`, but for the `recorded`, that has a copier's bindings.
    pub async fn copier_among(
        &self,
        live: &[Share],
        recorded: &[Share],
    ) -> anyhow::Result<Option<String>> {
        for share in live {
            let id = &share.version_id;
            if !among(recorded, id) && is_copier(&self.version(id).await?) {
                return Ok(Some(id.clone()));
            }
        }
        Ok(None)
    }

    /// Deploys `recorded`, unless somebody else's deployment without `ours` is live.
    pub async fn restore(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
    ) -> Restored {
        let forced = self.forced();
        let until = Instant::now() + RESTORE;
        let mut wait = Duration::from_secs(1);
        loop {
            // Nothing is deployed over what can't be seen: it may be somebody else's.
            let live = self.look().await;
            let mut unknown = None;
            match &live {
                // Any share of the traffic means the copier is live.
                Ok(live) if among(live, ours) => meanwhile.replaces(live, ours),
                Ok(live) if !same(live, recorded) => {
                    match self.copier_among(live, recorded).await {
                        Ok(None) => {
                            let left = live.iter().map(|share| share.version_id.clone());
                            meanwhile.left.extend(left);
                            return Restored::Others;
                        }
                        Ok(Some(id)) => {
                            let reason = format!("version {id}, which is live, is a copier too");
                            return Restored::Failed(reason);
                        }
                        Err(error) => {
                            unknown = Some(format!(
                                "can't tell whether what was deployed meanwhile is a copier: \
                                 {error:#}"
                            ));
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => unknown = Some(format!("can't tell what is live: {error:#}")),
            }
            let failed = match unknown {
                Some(reason) => reason,
                None => match self.deploy(&forced, recorded).await {
                    Ok(()) => match self.live().await {
                        Ok(live) if same(&live, recorded) => return Restored::Back,
                        Ok(_) => "another deployment is live".to_owned(),
                        Err(error) => format!("{error:#}"),
                    },
                    Err(error) => error.to_string(),
                },
            };
            if Instant::now() + wait >= until {
                // The deployment may have been made, and its answer lost.
                let mut live = self.live().await;
                // It may be only now that the copier can be seen.
                if let Ok(seen) = &live
                    && among(seen, ours)
                {
                    meanwhile.replaces(seen, ours);
                    if self.deploy(&forced, recorded).await.is_ok() {
                        live = self.live().await;
                    }
                }
                return match live {
                    Ok(live) if same(&live, recorded) => Restored::Back,
                    _ => Restored::Failed(failed),
                };
            }
            sleep(wait).await;
            wait = (2 * wait).min(Duration::from_secs(8));
        }
    }
}
