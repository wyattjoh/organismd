//! Deploying the copier in the Worker's place, and the recorded versions again.
//!
//! All of the restoring is here. It happens once the deployment of the copier may have reached
//! Cloudflare, however what ran on it ended.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::api::{Api, Error};
use super::{is_copier, plain, text};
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

/// One entry of the Worker's deployments, which Cloudflare lists newest first.
#[derive(Default, Deserialize)]
pub struct Deployment {
    #[serde(default)]
    pub id: String,
    pub versions: Vec<Share>,
}

/// What was deployed since the recorded versions were, by this command and by others.
#[derive(Default)]
pub struct Meanwhile {
    /// The ID of the deployment that was recorded.
    base: String,
    /// The IDs of this command's own, but for the copier's.
    made: BTreeSet<String>,
    /// Whether one of those may have been made without an answer.
    unanswered: bool,
    /// The ID of somebody else's deployment that can't be made again.
    given_up: Option<String>,
    /// The versions that restoring replaced.
    pub replaced: BTreeSet<String>,
    /// The versions that were seen live and left alone.
    pub left: BTreeSet<String>,
}

impl Meanwhile {
    /// `base` is the ID of the deployment that was recorded.
    pub fn since(base: String) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    /// Notes what `live` has besides the copier's version `ours`.
    fn replaces(&mut self, live: &[Share], ours: &str) {
        let others = live.iter().filter(|share| share.version_id != ours);
        self.replaced
            .extend(others.map(|share| share.version_id.clone()));
    }

    /// What somebody else deployed last in place of the `recorded` versions, even if a deployment
    /// of this command is over it by now: nothing can be deployed on a condition, so another
    /// deployment can come between a look and what is sent after it.
    fn others<'a>(
        &self,
        history: &'a [Deployment],
        recorded: &[Share],
        ours: &str,
    ) -> Option<&'a Deployment> {
        // Without the recorded one, nothing says what is newer.
        let since =
            (history.iter()).position(|made| !self.base.is_empty() && made.id == self.base)?;
        let swapped = (history.iter()).position(|made| among(&made.versions, ours));
        let other = history[..since].iter().enumerate().find(|(at, made)| {
            let after = swapped.is_some_and(|swapped| *at < swapped);
            let unanswered = self.unanswered && after && same(&made.versions, recorded);
            let ours = among(&made.versions, ours) || self.made.contains(&made.id);
            !(ours || unanswered || made.versions.is_empty())
        });
        let (_, other) = other?;
        let wanted = !same(&other.versions, recorded) && self.given_up.as_ref() != Some(&other.id);
        wanted.then_some(other)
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

    /// The last deployments. The first is live, and has versions.
    pub async fn history(&self) -> anyhow::Result<Vec<Deployment>> {
        let answer = self.api.send(Method::GET, &self.path(), None, LOOK).await?;
        let listed = answer.result["deployments"].as_array();
        let history: Vec<Deployment> = (listed.into_iter().flatten())
            .map(|made| serde_json::from_value(made.clone()).unwrap_or_default())
            .collect();
        if history.first().is_none_or(|live| live.versions.is_empty()) {
            bail!("Worker {} has no deployment", self.worker);
        }
        Ok(history)
    }

    /// The versions that are live.
    pub async fn live(&self) -> anyhow::Result<Vec<Share>> {
        Ok(self.history().await?.swap_remove(0).versions)
    }

    /// The settings of the latest version, asked for a few times.
    pub async fn latest(&self) -> anyhow::Result<Value> {
        let mut latest = self.version("latest").await;
        for _ in 0..2 {
            if latest.is_ok() {
                break;
            }
            sleep(Duration::from_secs(1)).await;
            latest = self.version("latest").await;
        }
        latest
    }

    /// The settings of one version.
    pub async fn version(&self, id: &str) -> anyhow::Result<Value> {
        if !plain(id) {
            bail!("{id:?} is no version ID");
        }
        let path = format!("workers/workers/{}/versions/{id}", self.worker);
        Ok(self.api.get(&path).await?)
    }

    /// Answers the deployment's ID.
    async fn deploy(&self, shares: &[Share]) -> Result<String, Error> {
        let body = body(shares);
        let answer = self
            .api
            .send(Method::POST, &self.forced(), Some(&body), REQUEST)
            .await?;
        Ok(text(&answer.result["id"]))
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
                if let Err(error) = self.deploy(&copier).await {
                    match error {
                        Error::NotSent(_) => swap = Swap::NotSent,
                        Error::Refused(_) => swap = Swap::Refused,
                        Error::Unanswered(_) => {}
                    }
                    return Err(error.into());
                }
                swap = Swap::Answered;
                // The copier may be over what was deployed just before it.
                if let Ok(history) = self.history().await
                    && meanwhile.others(&history, recorded, ours).is_some()
                {
                    bail!("somebody else deployed the Worker just before the copier");
                }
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

    /// Restores, unless `recorded` is what is live, and not over what somebody else deployed.
    pub async fn unless_live(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
    ) -> Restored {
        match self.look_back().await {
            Ok(history)
                if same(&history[0].versions, recorded)
                    && meanwhile.others(&history, recorded, ours).is_none() =>
            {
                Restored::Back
            }
            _ => self.restore(recorded, ours, meanwhile).await,
        }
    }

    /// The last deployments, asked for a few times.
    async fn look_back(&self) -> anyhow::Result<Vec<Deployment>> {
        let mut history = self.history().await;
        for _ in 0..2 {
            if history.is_ok() {
                break;
            }
            sleep(Duration::from_secs(1)).await;
            history = self.history().await;
        }
        history
    }

    /// The live versions, asked for a few times.
    pub async fn look(&self) -> anyhow::Result<Vec<Share>> {
        Ok(self.look_back().await?.swap_remove(0).versions)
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

    /// Deploys `recorded`, or what somebody else deployed after it without `ours`, unless that
    /// is live.
    pub async fn restore(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
    ) -> Restored {
        let until = Instant::now() + RESTORE;
        let mut wait = Duration::from_secs(1);
        loop {
            if let Ok(restored) = self.restore_once(recorded, ours, meanwhile).await {
                return restored;
            }
            if Instant::now() + wait >= until {
                // The last answer may have been lost, or what is live be seen only now.
                let last = self.restore_once(recorded, ours, meanwhile).await;
                return match last {
                    Ok(restored) => restored,
                    Err(error) => self.without_others(recorded, ours, meanwhile, error).await,
                };
            }
            sleep(wait).await;
            wait = (2 * wait).min(Duration::from_secs(8));
        }
    }

    /// What is left when the time for restoring is over: the recorded versions are good enough if
    /// somebody else's can't be deployed again.
    async fn without_others(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
        error: anyhow::Error,
    ) -> Restored {
        if let Ok(history) = self.look_back().await
            && same(&history[0].versions, recorded)
        {
            if let Some(other) = meanwhile.others(&history, recorded, ours) {
                let versions = other.versions.iter().map(|share| share.version_id.clone());
                meanwhile.given_up = Some(other.id.clone());
                meanwhile.replaced.extend(versions);
            }
            return Restored::Back;
        }
        Restored::Failed(format!("{error:#}"))
    }

    /// One look, and a deployment if it takes one. The error says why to try again.
    async fn restore_once(
        &self,
        recorded: &[Share],
        ours: &str,
        meanwhile: &mut Meanwhile,
    ) -> anyhow::Result<Restored> {
        // Nothing is deployed over what can't be seen: it may be somebody else's.
        let history = (self.look_back().await).context("can't tell what is live")?;
        let live = &history[0].versions;
        let down = among(live, ours);
        let unread = "can't tell whether what was deployed meanwhile is a copier";
        let other = meanwhile.others(&history, recorded, ours);
        if down {
            // Any share of the traffic means the copier is live.
            meanwhile.replaces(live, ours);
        } else if !same(live, recorded) {
            if let Some(id) = (self.copier_among(live, recorded).await).context(unread)? {
                let reason = format!("version {id}, which is live, is a copier too");
                return Ok(Restored::Failed(reason));
            }
            if other.is_none_or(|other| same(&other.versions, live)) {
                let left = live.iter().map(|share| share.version_id.clone());
                meanwhile.left.extend(left);
                return Ok(Restored::Others);
            }
        }
        // The recorded ones take the copier's place even while somebody else's can't be read.
        let (mut wanted, mut later) = (recorded, None);
        if let Some(other) = other {
            match self.copier_among(&other.versions, recorded).await {
                Ok(None) => wanted = &other.versions,
                // Another run's, which that run takes away.
                Ok(Some(_)) => meanwhile.given_up = Some(other.id.clone()),
                // What is live is somebody else's or the recorded one, so there is no hurry.
                Err(error) if !down => return Err(error.context(unread)),
                Err(error) => later = Some(error.context(unread)),
            }
        }
        let swapped = history.iter().any(|made| among(&made.versions, ours));
        if !(swapped && same(live, wanted)) {
            let made = self.deploy_ours(wanted, meanwhile).await;
            if let Err(error) = made {
                // Nor do they wait for one that can't be deployed.
                if down && !same(wanted, recorded) {
                    self.deploy_ours(recorded, meanwhile).await?;
                }
                return Err(error.into());
            }
        }
        if let Some(later) = later {
            return Err(later);
        }
        let history = self.history().await?;
        if !same(&history[0].versions, wanted) {
            bail!("another deployment is live");
        }
        let other = meanwhile.others(&history, recorded, ours);
        if other.is_some_and(|other| !same(&other.versions, wanted)) {
            bail!("the restore replaced what somebody else had just deployed");
        }
        Ok(if same(wanted, recorded) {
            Restored::Back
        } else {
            Restored::Others
        })
    }

    async fn deploy_ours(&self, shares: &[Share], meanwhile: &mut Meanwhile) -> Result<(), Error> {
        let made = self.deploy(shares).await;
        meanwhile.unanswered |= matches!(made, Err(Error::Unanswered(_)));
        meanwhile.made.insert(made?);
        Ok(())
    }
}
