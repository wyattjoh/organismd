//! Changing a running App: recording the change in the Registry, then
//! bringing its Nodes in line one at a time. A Node whose environment or
//! share of the host changed is drained with a handoff-preserving shutdown
//! and replaced, and the next waits until the replacement is healthy.
//! Scaling only adds or drains Nodes, except that an App without explicit
//! limits shares its part of the host between its Nodes, so its Nodes also
//! roll out their new share.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;

use super::{AppView, Error, Supervisor};
use crate::app::Patch;
use crate::celld::{Node, log_line};
use crate::registry::Record;

/// How long a Node stays running once Ingress stops routing to it, so a
/// request already routed there reaches it before it drains.
const RETIRE_GRACE: Duration = Duration::from_secs(1);
/// How long a replacement Node may take to become healthy.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(90);
const HEALTH_POLL: Duration = Duration::from_millis(250);

enum Step {
    Done,
    Keep,
    Add,
    Replace(Arc<Node>),
}

impl Supervisor {
    /// Applies `patch` to the App: refused when it no longer fits the host
    /// budget, written to the Registry, then rolled out to the App's Nodes.
    /// The other Apps' shares follow it.
    pub async fn update(self: &Arc<Self>, name: &str, patch: Patch) -> Result<AppView, Error> {
        let lock = self.live_entry(name, |entry| entry.commit.clone())?;
        let supervisor = self.clone();
        let name = name.to_string();
        // Its own task, so a caller that goes away can't leave the change
        // half rolled out.
        tokio::spawn(async move {
            let _changing = lock.lock().await;
            supervisor.record_change(&name, patch).await?;
            supervisor.roll(&name).await?;
            supervisor.rebalance(&name);
            supervisor.live_entry(&name, |entry| entry.view())
        })
        .await
        .map_err(|error| Error::Internal(anyhow!("the change to App failed: {error}")))?
    }

    async fn record_change(&self, name: &str, patch: Patch) -> Result<(), Error> {
        let _changing = self.changing.lock().await;
        self.refuse_while_closing()?;
        let record = {
            let apps = self.apps.lock().unwrap();
            let entry = apps
                .get(name)
                .filter(|entry| !entry.deleting)
                .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
            let app = patch
                .apply(&entry.app)
                .validated()
                .map_err(Error::Invalid)?;
            self.check_budget(&apps, &app)?;
            Record {
                app,
                ..entry.record()
            }
        };
        self.registry.put(&record).await.map_err(Error::Internal)?;
        self.live_entry(name, |entry| entry.app = record.app)
    }

    /// Brings the App's Nodes in line with its config: drains the Nodes past
    /// its count, then, one place at a time, starts a missing Node or
    /// replaces one whose environment is no longer the one it would start
    /// with, waiting for it to be healthy once the App has a Deployment.
    /// Runs with the App's lock held.
    async fn roll(self: &Arc<Self>, name: &str) -> Result<(), Error> {
        let prefix = format!("[{name}]");
        loop {
            let surplus = self.live_entry(name, |entry| {
                (entry.nodes.len() > entry.app.nodes).then(|| {
                    let node = entry.nodes.last().expect("more than zero").clone();
                    node.retire();
                    node
                })
            })?;
            let Some(node) = surplus else {
                break;
            };
            log_line(
                false,
                &prefix,
                &format!("organism: draining Node {}", node.name),
            );
            node.stop().await;
            self.live_entry(name, |entry| {
                entry.nodes.retain(|held| !Arc::ptr_eq(held, &node));
            })?;
        }

        for index in 0.. {
            let (step, deployed) = {
                let apps = self.apps.lock().unwrap();
                self.refuse_while_closing()?;
                let entry = live_in(&apps, name)?;
                let step = if index >= entry.app.nodes {
                    Step::Done
                } else if index >= entry.nodes.len() {
                    Step::Add
                } else {
                    let node = &entry.nodes[index];
                    let wanted = self.node_env(&apps, &entry.app).map_err(Error::Internal)?;
                    if node.env == wanted {
                        Step::Keep
                    } else {
                        node.retire();
                        Step::Replace(node.clone())
                    }
                };
                (step, entry.version.is_some())
            };
            let replaced = match step {
                Step::Done => break,
                Step::Keep => continue,
                Step::Add => None,
                Step::Replace(node) => {
                    if deployed && node.running() {
                        tokio::time::sleep(RETIRE_GRACE).await;
                    }
                    log_line(
                        false,
                        &prefix,
                        &format!(
                            "organism: replacing Node {} with a changed config",
                            node.name
                        ),
                    );
                    node.stop().await;
                    Some(node)
                }
            };
            {
                let mut apps = self.apps.lock().unwrap();
                self.refuse_while_closing()?;
                live_in(&apps, name)?;
                let node = Arc::new(
                    self.spawn_node(&apps, name, index, 0)
                        .map_err(Error::Internal)?,
                );
                let nodes = &mut apps.get_mut(name).expect("checked above").nodes;
                match replaced.and_then(|old| nodes.iter().position(|held| Arc::ptr_eq(held, &old)))
                {
                    Some(place) => nodes[place] = node.clone(),
                    None => nodes.push(node.clone()),
                }
                self.supervise(name.to_string(), node);
            }
            if deployed {
                self.wait_healthy(name, index).await?;
            }
        }
        Ok(())
    }

    /// Waits until Node `index` of the App is healthy, whichever Node holds
    /// that place by then.
    async fn wait_healthy(&self, name: &str, index: usize) -> Result<(), Error> {
        let deadline = Instant::now() + HEALTH_TIMEOUT;
        loop {
            self.refuse_while_closing()?;
            let node = self.live_entry(name, |entry| entry.nodes.get(index).cloned())?;
            if let Some(node) = node
                && node.check_health().await
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Internal(anyhow!(
                    "Node {index} of App {name} was not healthy after {}s",
                    HEALTH_TIMEOUT.as_secs()
                )));
            }
            tokio::time::sleep(HEALTH_POLL).await;
        }
    }

    /// Rolls out the new share of the host to every other App whose Nodes
    /// run with more than it, since Apps coming, going, and changing their
    /// limits move what the Apps without limits get. A share that grew waits
    /// for each Node's next start instead, so it costs no App a restart.
    pub(super) fn rebalance(self: &Arc<Self>, except: &str) {
        let stale: Vec<_> = {
            let apps = self.apps.lock().unwrap();
            apps.iter()
                .filter(|(name, entry)| *name != except && !entry.deleting)
                .filter(|(_, entry)| {
                    self.node_env(&apps, &entry.app).is_ok_and(|wanted| {
                        entry.nodes.iter().any(|node| over_share(node, &wanted))
                    })
                })
                .map(|(name, entry)| (name.clone(), entry.commit.clone()))
                .collect()
        };
        for (name, lock) in stale {
            let supervisor = self.clone();
            tokio::spawn(async move {
                let _changing = lock.lock().await;
                // An App deleted meanwhile, or organismd stopping, has no
                // Nodes left to roll.
                if let Err(Error::Internal(error)) = supervisor.roll(&name).await {
                    log_line(
                        true,
                        &format!("[{name}]"),
                        &format!("organism: could not roll out a new share of the host: {error:#}"),
                    );
                }
            });
        }
    }
}

/// Whether the Node runs with more of the host than the `wanted`
/// environment gives it.
fn over_share(node: &Node, wanted: &[(String, String)]) -> bool {
    ["CELLD_MAX_RSS_MB", "CELLD_PLACEMENT_WEIGHT"]
        .into_iter()
        .any(|key| {
            let share = wanted
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, value)| value.parse::<u64>().ok());
            matches!((super::node_setting(node, key), share), (Some(held), Some(share)) if held > share)
        })
}

fn live_in<'a>(
    apps: &'a std::collections::BTreeMap<String, super::Entry>,
    name: &str,
) -> Result<&'a super::Entry, Error> {
    let entry = apps
        .get(name)
        .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
    if entry.deleting {
        return Err(Error::Conflict(format!("App {name} is being deleted")));
    }
    Ok(entry)
}
