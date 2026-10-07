//! Changing a running App: recording the change in the Registry, then
//! bringing its Node in line. A Node whose environment or share of the host
//! changed is drained and replaced, and the change waits until the
//! replacement is healthy; a share that grew waits for the Node's next
//! start. A change never touches another App's Node: its share changes when
//! it next starts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;

use super::{AppView, Deletion, Error, Supervisor, replaced};
use crate::app::Patch;
use crate::celld::{Node, Shutdown, log_line};
use crate::registry::Record;
use crate::state::{self, Claim};

/// How long a Node stays running once Ingress stops routing to it, so a
/// request already routed there reaches it before it drains.
const RETIRE_GRACE: Duration = Duration::from_secs(1);
/// How long a replacement Node may take to become healthy.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(90);
const HEALTH_POLL: Duration = Duration::from_millis(250);

impl Supervisor {
    /// Applies `patch` to the App: refused when it no longer fits the host
    /// budget, written to the Registry, then rolled out to the App's Node.
    /// Other Apps' Nodes keep their share until they next start. A change
    /// that presents a Stack lease is refused, before anything is written,
    /// unless the lease is live and its stack and stage manage the App, and
    /// its Registry write is abandoned the moment the lease stops being
    /// live. Once that write lands the change is the App's, and its Node
    /// follows it whatever becomes of the lease; the change then answers 409
    /// if the lease was lost before it finished.
    pub async fn update(
        self: &Arc<Self>,
        name: &str,
        patch: Patch,
        claim: Option<Claim>,
    ) -> Result<AppView, Error> {
        let (lock, created) =
            self.live_entry(name, |entry| (entry.commit.clone(), entry.created))?;
        let supervisor = self.clone();
        let name = name.to_string();
        // Its own task, so a caller that goes away can't leave the change
        // half rolled out.
        tokio::spawn(async move {
            let _changing = lock.lock().await;
            let limits = supervisor
                .record_change(&name, created, patch, claim.clone())
                .await?;
            supervisor.roll(&name, limits).await?;
            let view = supervisor.live_entry(&name, |entry| entry.view())?;
            let view = supervisor.with_service(view);
            state::check(claim.as_ref()).await.map_err(|refused| match refused {
                Error::Conflict(why) => Error::Conflict(format!(
                    "the change to App {name} is recorded and rolled out, but its Stack lease was lost before it finished: {why}"
                )),
                refused => refused,
            })?;
            Ok(view)
        })
        .await
        .map_err(|error| Error::Internal(anyhow!("the change to App failed: {error}")))?
    }

    /// Records the change to incarnation `created` of the App and returns
    /// which of the App's own limits it changed.
    async fn record_change(
        &self,
        name: &str,
        created: u64,
        patch: Patch,
        claim: Option<Claim>,
    ) -> Result<Limits, Error> {
        let _changing = self.changing.lock().await;
        self.refuse_while_closing()?;
        // Neither a create nor, while this change holds the App's lock, a
        // delete can replace the App from here on.
        let (managed_by, fallback) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps
                .get(name)
                .filter(|entry| entry.deletion == Deletion::Live)
                .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
            if entry.created != created {
                return Err(replaced(name));
            }
            (entry.managed_by.clone(), entry.record())
        };
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let (record, changed) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps
                .get(name)
                .filter(|entry| entry.deletion == Deletion::Live)
                .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
            let app = patch
                .apply(&entry.app)
                .validated(self.tailscale.is_none())
                .map_err(Error::Invalid)?;
            self.check_tailscale(&app)?;
            self.check_budget(&apps, &app)?;
            let changed = Limits {
                memory: app.memory_mb != entry.app.memory_mb,
                weight: app.placement_weight != entry.app.placement_weight,
            };
            let record = Record {
                app,
                ..entry.record()
            };
            (record, changed)
        };
        self.write_record(&record, claim.as_ref(), fallback).await?;
        self.live_entry(name, |entry| entry.app = record.app)?;
        self.changed.notify_one();
        self.publish_services();
        Ok(changed)
    }

    /// Brings the App's Node in line with its config: replaces it when its
    /// environment is no longer the one it would start with, and waits for
    /// the replacement to be healthy once the App has a Deployment. Runs with
    /// the App's lock held. A share of the host that only grew because other
    /// Apps changed waits for the Node's next start; an explicit limit, and
    /// any limit this change set in `limits`, rolls out whichever way it
    /// moved.
    async fn roll(self: &Arc<Self>, name: &str, limits: Limits) -> Result<(), Error> {
        let (node, deployed) = {
            let apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = live_in(&apps, name)?;
            let Some(node) = &entry.node else {
                return Ok(());
            };
            let wanted = self.node_env(&apps, &entry.app).map_err(Error::Internal)?;
            let exact = Limits {
                memory: limits.memory || entry.app.memory_mb.is_some(),
                weight: limits.weight || entry.app.placement_weight.is_some(),
            };
            if !outdated(node, &wanted, exact) {
                return Ok(());
            }
            node.retire();
            (node.clone(), entry.version.is_some())
        };
        log_line(
            false,
            &format!("[{name}]"),
            &format!(
                "organism: replacing Node {} with a changed config",
                node.name
            ),
        );
        // A lone Node has no peer to take its cells, so it keeps them and
        // resumes them as itself.
        drain(&node, deployed, Shutdown::Preserve).await;
        {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            live_in(&apps, name)?;
            let held = |apps: &std::collections::BTreeMap<String, super::Entry>| {
                apps[name]
                    .node
                    .as_ref()
                    .is_some_and(|held| Arc::ptr_eq(held, &node))
            };
            // The replacement starts again as the drained Node, at its
            // generation and on its public port.
            let replacement = match self.spawn_node(&apps, name, 0, Some(node.public.port())) {
                Ok(replacement) => Arc::new(replacement),
                Err(error) => {
                    // The drained Node stays the App's, failed, and is
                    // restarted with the App's backoff like a crashed one,
                    // so a failed start never leaves the App without one.
                    let error = error.context("start the Node with the changed config");
                    if held(&apps) {
                        node.set_failure(format!("{error:#}"));
                        node.reinstate();
                        self.supervise(name.to_string(), node.clone());
                        self.changed.notify_one();
                    }
                    return Err(Error::Internal(error));
                }
            };
            if !held(&apps) {
                replacement.retire();
                replacement.kill_now();
                return Err(Error::Conflict(format!("App {name} changed meanwhile")));
            }
            apps.get_mut(name).expect("checked above").node = Some(replacement.clone());
            if replacement.public != node.public {
                log_line(
                    false,
                    &format!("[{name}/{}]", replacement.name),
                    &format!(
                        "organism: replaced on public port {}, since {} was taken",
                        replacement.public, node.public
                    ),
                );
                self.record_port(name);
            }
            self.supervise(name.to_string(), replacement);
            self.changed.notify_one();
        }
        if deployed {
            self.wait_healthy(name).await?;
        }
        Ok(())
    }

    /// Waits until the App's Node is healthy, whichever Node it is by then.
    async fn wait_healthy(&self, name: &str) -> Result<(), Error> {
        let deadline = Instant::now() + HEALTH_TIMEOUT;
        loop {
            self.refuse_while_closing()?;
            let node = self.live_entry(name, |entry| entry.node.clone())?;
            if let Some(node) = node
                && node.check_health().await
            {
                self.changed.notify_one();
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Internal(anyhow!(
                    "the Node of App {name} was not healthy after {}s",
                    HEALTH_TIMEOUT.as_secs()
                )));
            }
            tokio::time::sleep(HEALTH_POLL).await;
        }
    }
}

/// The settings that are the Node's share of the host.
const SHARE_ENV: [&str; 2] = ["CELLD_MAX_RSS_MB", "CELLD_PLACEMENT_WEIGHT"];

/// One flag per share of the host: memory, then placement weight.
#[derive(Clone, Copy)]
struct Limits {
    memory: bool,
    weight: bool,
}

/// Whether the Node must be replaced to run with the `wanted` environment:
/// the App's own settings changed, a share in `exact` differs, or another
/// share shrank. A share that only grew waits for the Node's next start, so
/// it costs no restart.
fn outdated(node: &Node, wanted: &[(String, String)], exact: Limits) -> bool {
    let own = |env: &[(String, String)]| {
        env.iter()
            .filter(|(key, _)| !SHARE_ENV.contains(&key.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    };
    let moved = SHARE_ENV
        .into_iter()
        .zip([exact.memory, exact.weight])
        .any(|(key, exact)| {
            let share = wanted
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, value)| value.parse::<u64>().ok());
            match (super::node_setting(node, key), share) {
                (Some(held), Some(share)) if exact => held != share,
                (Some(held), Some(share)) => held > share,
                (held, share) => held != share,
            }
        });
    own(&node.env) != own(wanted) || moved
}

/// Stops a retired Node, first giving Ingress time to stop sending it
/// requests it already routed there.
async fn drain(node: &Node, deployed: bool, mode: Shutdown) {
    if deployed && node.running() {
        tokio::time::sleep(RETIRE_GRACE).await;
    }
    node.stop(mode).await;
}

fn live_in<'a>(
    apps: &'a std::collections::BTreeMap<String, super::Entry>,
    name: &str,
) -> Result<&'a super::Entry, Error> {
    let entry = apps
        .get(name)
        .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
    if entry.deletion != Deletion::Live {
        return Err(Error::Conflict(format!("App {name} is being deleted")));
    }
    Ok(entry)
}
