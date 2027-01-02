//! Deploying the copier in the Worker's place, and the recorded versions again.
//!
//! All of the restoring is here. It happens once the deployment of the copier may have reached
//! Cloudflare, however what ran on it ended.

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
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Deployment {
    pub id: String,
    pub versions: Vec<Share>,
}

impl Deployment {
    /// Whether it can be told from any other, and names what it deployed.
    fn known(&self) -> bool {
        let mut versions = self.versions.iter();
        plain(&self.id)
            && !self.versions.is_empty()
            && versions.all(|share| plain(&share.version_id))
    }
}

/// What became of the copier's deployment.
enum Sent {
    Not,
    Refused,
    /// No answer came, and until then it is waited for.
    Unanswered(Instant),
    /// Its ID.
    Answered(String),
}

/// What a list of deployments shows.
enum Shows {
    /// This command's copier is live.
    Copier,
    /// Its deployment isn't there yet.
    Unlisted,
    Before,
    Other,
}

/// The swap of the copier for what was live before.
pub struct Swap {
    before: Deployment,
    /// The copier's version.
    copier: String,
    sent: Sent,
    /// The ID of the restore that Cloudflare answered. Nothing is deployed after it.
    restored: Option<String>,
    /// How many restores were sent.
    pub restores: usize,
}

impl Swap {
    pub fn new(before: Deployment, copier: String) -> Self {
        Self {
            before,
            copier,
            sent: Sent::Not,
            restored: None,
            restores: 0,
        }
    }

    /// Whether its deployment may still take effect unseen.
    pub fn unanswered(&self) -> bool {
        matches!(self.sent, Sent::Unanswered(_)) && self.restores == 0
    }

    /// Whether `deployment` is the copier's that this command made. Without an answer it is told
    /// by the copier's version having all the traffic, which only this command uploaded.
    fn made(&self, deployment: &Deployment) -> bool {
        match &self.sent {
            Sent::Not => false,
            Sent::Answered(id) => deployment.id == *id,
            _ => same(&deployment.versions, &whole(&self.copier)),
        }
    }

    fn shows(&self, history: &[Deployment]) -> Shows {
        let live = &history[0];
        if self.made(live) {
            return Shows::Copier;
        }
        let seen =
            self.restored.as_ref() == Some(&live.id) || history.iter().any(|made| self.made(made));
        let awaited = match &self.sent {
            Sent::Not | Sent::Refused => false,
            Sent::Unanswered(until) => Instant::now() < *until,
            Sent::Answered(_) => true,
        };
        if awaited && !seen {
            Shows::Unlisted
        } else if same(&live.versions, &self.before.versions) {
            Shows::Before
        } else {
            Shows::Other
        }
    }

    /// What somebody else deployed since, and isn't live any more, or `None` where the list doesn't
    /// tell.
    fn others(&self, history: &[Deployment]) -> Option<Vec<Deployment>> {
        let since = history.iter().position(|made| made.id == self.before.id)?;
        let since = &history[..since];
        let others = since.iter().skip(1).filter(|made| {
            let ours = self.made(made) || self.restored.as_ref() == Some(&made.id);
            !ours && !same(&made.versions, &self.before.versions)
        });
        (since.iter().all(Deployment::known)).then(|| others.cloned().collect())
    }
}

/// The deployments of one Worker.
pub struct Deployments<'a> {
    pub api: &'a Api,
    pub worker: &'a str,
}

/// How the Worker was left.
pub enum Restored {
    /// The recorded versions are live, or nothing was ever deployed. Holds what somebody else
    /// deployed meanwhile, which this command may have gone over, or `None` if that isn't known.
    Back(Option<Vec<Deployment>>),
    /// Somebody else deployed this meanwhile, and it stays.
    Others(Deployment),
    /// Why the recorded versions aren't known to be live.
    Failed(String),
}

fn whole(version: &str) -> [Share; 1] {
    [Share {
        version_id: version.to_owned(),
        percentage: 100.0,
    }]
}

/// The versions and their shares, to say them.
pub fn shown(shares: &[Share]) -> String {
    let shares: Vec<String> = (shares.iter())
        .map(|share| format!("{} ({}%)", share.version_id, share.percentage))
        .collect();
    shares.join(", ")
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

    /// The last deployments. The first is live, and has an ID and versions.
    async fn history(&self) -> anyhow::Result<Vec<Deployment>> {
        let answer = self.api.send(Method::GET, &self.path(), None, LOOK).await?;
        let listed = answer.result["deployments"].as_array();
        let history: Vec<Deployment> = (listed.into_iter().flatten())
            .map(|made| serde_json::from_value(made.clone()).unwrap_or_default())
            .collect();
        if !history.first().is_some_and(Deployment::known) {
            bail!(
                "Cloudflare names no live deployment of Worker {}",
                self.worker
            );
        }
        Ok(history)
    }

    /// What is live.
    pub async fn live(&self) -> anyhow::Result<Deployment> {
        Ok(self.history().await?.swap_remove(0))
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
        let id = text(&answer.result["id"]);
        if !plain(&id) {
            let reason = "Cloudflare answered the deployment without an ID";
            return Err(Error::Unanswered(reason.into()));
        }
        Ok(id)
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

    /// Runs `work` while the copier has all the traffic, unless `interrupted`, then deploys what
    /// was live before. Nothing stops the restore.
    pub async fn swapped<T>(
        &self,
        swap: &mut Swap,
        interrupted: impl Future<Output = ()>,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> (anyhow::Result<T>, Restored) {
        let result = tokio::select! {
            // So that nothing is sent after an interrupt.
            biased;
            () = interrupted => Err(anyhow!("interrupted")),
            result = async {
                swap.sent = Sent::Unanswered(Instant::now() + REQUEST + LATE);
                let answer = self.deploy(&whole(&swap.copier)).await;
                swap.sent = match &answer {
                    Ok(id) => Sent::Answered(id.clone()),
                    Err(Error::NotSent(_)) => Sent::Not,
                    Err(Error::Refused(_)) => Sent::Refused,
                    Err(Error::Unanswered(_)) => Sent::Unanswered(Instant::now() + LATE),
                };
                answer?;
                self.went_over(swap).await?;
                work.await
            } => result,
        };
        match &mut swap.sent {
            Sent::Not => return (result, Restored::Back(Some(Vec::new()))),
            // An interrupt may have cut the wait short.
            Sent::Unanswered(until) => *until = Instant::now() + LATE,
            _ => {}
        }
        (result, self.restore(swap).await)
    }

    /// Fails unless the copier is seen to be live in place of what was recorded, and of nothing
    /// that came between the last look and the swap.
    async fn went_over(&self, swap: &Swap) -> anyhow::Result<()> {
        for _ in 0..5 {
            if let Ok(history) = self.history().await
                && let [live, under, ..] = &history[..]
                && swap.made(live)
            {
                if under.id == swap.before.id {
                    return Ok(());
                }
                bail!("somebody else deployed the Worker just before the copier");
            }
            sleep(Duration::from_secs(1)).await;
        }
        bail!("can't tell what the copier was deployed over, so nothing was copied")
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

    /// What is live, asked for a few times.
    pub async fn look(&self) -> anyhow::Result<Deployment> {
        Ok(self.look_back().await?.swap_remove(0))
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

    /// Deploys what was live before, and only over the copier's deployment that this command made.
    /// Anything else that is live stays.
    pub async fn restore(&self, swap: &mut Swap) -> Restored {
        let until = Instant::now() + RESTORE;
        let mut wait = Duration::from_secs(1);
        loop {
            let error = match self.restore_once(swap).await {
                Ok(restored) => return restored,
                Err(error) => error,
            };
            if Instant::now() + wait >= until {
                // The answer of the last restore may have been lost.
                return match self.left(swap).await {
                    Ok(Some(restored)) => restored,
                    _ => Restored::Failed(format!("{error:#}")),
                };
            }
            sleep(wait).await;
            wait = (2 * wait).min(Duration::from_secs(8));
        }
    }

    /// One look, and right after it a deployment if it takes one. The error says why to try again.
    async fn restore_once(&self, swap: &mut Swap) -> anyhow::Result<Restored> {
        if let Some(restored) = self.left(swap).await? {
            return Ok(restored);
        }
        // The list may lag, and somebody else may have deployed since.
        if swap.restored.is_some() {
            bail!("the restore was answered, and the copier is still listed as live");
        }
        swap.restores += 1;
        swap.restored = Some(self.deploy(&swap.before.versions).await?);
        let restored = self.left(swap).await?;
        restored.context("the copier is still live")
    }

    /// How the Worker is left, or `None` while this command's copier is live. Writes nothing.
    async fn left(&self, swap: &Swap) -> anyhow::Result<Option<Restored>> {
        let history = (self.look_back().await).context("can't tell what is live")?;
        let live = &history[0];
        match swap.shows(&history) {
            Shows::Copier => return Ok(None),
            Shows::Unlisted => bail!(
                "the copier's deployment isn't listed yet; live is {}",
                shown(&live.versions)
            ),
            Shows::Before => return Ok(Some(Restored::Back(swap.others(&history)))),
            Shows::Other => {}
        }
        let copier = if among(&live.versions, &swap.copier) {
            Some(swap.copier.clone())
        } else {
            (self
                .copier_among(&live.versions, &swap.before.versions)
                .await)
                .context("can't tell whether what was deployed meanwhile is a copier")?
        };
        Ok(Some(match copier {
            None => Restored::Others(live.clone()),
            Some(id) => Restored::Failed(format!(
                "somebody else deployed {}, and version {id} is a copier",
                shown(&live.versions)
            )),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(id: &str, version: &str) -> Deployment {
        Deployment {
            id: id.into(),
            versions: whole(version).into(),
        }
    }

    #[test]
    fn a_swap_that_was_never_sent_is_not_waited_for() {
        let swap = Swap::new(made("first", "v1"), "copier".into());
        assert!(!swap.unanswered());
        let history = [made("first", "v1")];
        assert!(matches!(swap.shows(&history), Shows::Before));
        // Somebody else deployed the copier's version.
        let history = [made("second", "copier"), made("first", "v1")];
        assert!(matches!(swap.shows(&history), Shows::Other));
    }

    #[test]
    fn an_answered_swap_is_waited_for_and_told_by_its_id() {
        let mut swap = Swap::new(made("first", "v1"), "copier".into());
        swap.sent = Sent::Answered("second".into());
        let history = [made("first", "v1")];
        assert!(matches!(swap.shows(&history), Shows::Unlisted));
        let history = [made("second", "copier"), made("first", "v1")];
        assert!(matches!(swap.shows(&history), Shows::Copier));
        let history = [made("third", "copier"), made("second", "copier")];
        assert!(matches!(swap.shows(&history), Shows::Other));
    }
}
