//! Deploying the copier in the Worker's place, and the recorded versions again.
//!
//! All of the restoring is here. It happens once the deployment of the copier may have reached
//! Cloudflare, however what ran on it ended.

use std::time::Duration;

use anyhow::{anyhow, bail};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::api::{Api, Error};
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
    Answered,
}

pub fn same(one: &[Share], other: &[Share]) -> bool {
    one.len() == other.len() && one.iter().all(|share| other.contains(share))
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

    async fn deploy(&self, path: &str, shares: &[Share]) -> Result<(), Error> {
        let body = body(shares);
        self.api
            .send(Method::POST, path, Some(&body), REQUEST)
            .await?;
        Ok(())
    }

    /// The commands that deploy `recorded` again, for when this command can't.
    pub fn by_hand(&self, recorded: &[Share]) -> [String; 2] {
        let url = self.api.url(&format!("{}?force=true", self.path()));
        let curl = format!(
            "curl -X POST {} -H \"Authorization: Bearer $CLOUDFLARE_API_TOKEN\" \
             -H 'Content-Type: application/json' -d {}",
            quoted(url.as_ref()),
            quoted(body(recorded).to_string().as_ref())
        );
        let versions: Vec<String> = (recorded.iter())
            .map(|share| {
                let version = format!("{}@{}%", share.version_id, share.percentage);
                quoted(version.as_ref())
            })
            .collect();
        let wrangler = format!(
            "npx wrangler versions deploy {} --name {} --durable-objects-code-update-mode immediate",
            versions.join(" "),
            quoted(self.worker.as_ref())
        );
        [curl, wrangler]
    }

    /// Runs `work` while the version `ours` has all the traffic, unless `interrupted`, then
    /// deploys `recorded` again. Nothing stops the restore.
    pub async fn swapped<T>(
        &self,
        recorded: &[Share],
        ours: &str,
        interrupted: impl Future<Output = ()>,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> (anyhow::Result<T>, Restored) {
        let ours = [Share {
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
                if let Err(error) = self.deploy(&self.path(), &ours).await {
                    match error {
                        Error::NotSent(_) => swap = Swap::NotSent,
                        Error::Refused(_) => swap = Swap::Answered,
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
            Swap::Answered => self.restore(recorded, &ours).await,
            Swap::Unanswered => match self.restore(recorded, &ours).await {
                Restored::Back => {
                    sleep(LATE).await;
                    match self.live().await {
                        Ok(live) if same(&live, recorded) => Restored::Back,
                        Ok(live) if !same(&live, &ours) => Restored::Others,
                        _ => self.restore(recorded, &ours).await,
                    }
                }
                restored => restored,
            },
        };
        (result, restored)
    }

    async fn restore(&self, recorded: &[Share], ours: &[Share]) -> Restored {
        let forced = format!("{}?force=true", self.path());
        let until = Instant::now() + RESTORE;
        let mut wait = Duration::from_secs(1);
        loop {
            // Asked a few times before deploying over what may be somebody else's.
            let mut live = self.live().await;
            for _ in 0..2 {
                if live.is_ok() {
                    break;
                }
                sleep(Duration::from_secs(1)).await;
                live = self.live().await;
            }
            if let Ok(live) = live
                && !same(&live, ours)
                && !same(&live, recorded)
            {
                return Restored::Others;
            }
            let failed = match self.deploy(&forced, recorded).await {
                Ok(()) => match self.live().await {
                    Ok(live) if same(&live, recorded) => return Restored::Back,
                    Ok(_) => "another deployment is live".to_owned(),
                    Err(error) => format!("{error:#}"),
                },
                Err(error) => error.to_string(),
            };
            if Instant::now() + wait >= until {
                // The deployment may have been made, and its answer lost.
                return match self.live().await {
                    Ok(live) if same(&live, recorded) => Restored::Back,
                    _ => Restored::Failed(failed),
                };
            }
            sleep(wait).await;
            wait = (2 * wait).min(Duration::from_secs(8));
        }
    }
}
