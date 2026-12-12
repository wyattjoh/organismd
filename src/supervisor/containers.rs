//! Fitting an App's containers into its Nodes' memory. A Node counts each
//! running container's instance-type cap against its own limit
//! (`CELLD_MAX_RSS_MB`), so a Node whose limit can't hold the largest
//! container and celld itself would shed its cells for good.

use super::{Error, Supervisor, env_setting, live, not_found, resources};
use crate::artifact::{Artifact, NODE_HEADROOM_MB};
use crate::celld::MAX_RSS_ENV;

impl Supervisor {
    /// Refuses to Commit `artifact` to App `name` when a Node's memory limit,
    /// explicit or its share of the host budget, is below what the
    /// Artifact's containers need. Both the share a Node would start with now
    /// and the limit each running Node started with must fit.
    pub(super) fn check_container_memory(
        &self,
        name: &str,
        artifact: &Artifact,
    ) -> Result<(), Error> {
        let Some(needed) = artifact.container_memory_mb() else {
            return Ok(());
        };
        // A confined Node can't reach the container engine's socket.
        if self.sandbox.is_some() {
            return Err(Error::Conflict(format!(
                "App {name}'s Worker declares containers, which Nodes can't run under sandbox.mode \"landlock\" yet; deploy it to an Organism with sandbox.mode \"none\""
            )));
        }
        let memory = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            let ceiling =
                resources::ceiling_mb(&self.budget, &live(&apps).collect::<Vec<_>>(), &entry.app)
                    .map_err(Error::Conflict)?;
            entry
                .node
                .iter()
                .filter_map(|node| env_setting(&node.env, MAX_RSS_ENV))
                .fold(ceiling, u64::min)
        };
        if memory >= needed {
            return Ok(());
        }
        Err(Error::Conflict(format!(
            "App {name}'s Node has {memory} MB of memory, but its containers need {needed} MB: the largest instance type plus {NODE_HEADROOM_MB} MB for celld itself; set a larger memoryMb on the App or raise the host budget"
        )))
    }
}
