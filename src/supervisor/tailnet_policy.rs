//! What the tailnet policy of the committed Apps is made of.

use super::{Deletion, Error, Supervisor};
use crate::tailnet_policy::{self, App, Gate, Machine, Organism};

impl Supervisor {
    /// The tailnet policy the committed Apps need, as HuJSON text.
    pub fn tailnet_policy(&self) -> Result<String, Error> {
        let Some(config) = &self.tailnet else {
            return Err(Error::Conflict(
                "this Organism has no tailscale settings, so its Apps need no tailnet policy"
                    .into(),
            ));
        };
        let public = self.public.as_ref().map(|public| public.config());
        let apps = (self.apps.lock().unwrap().iter())
            .filter(|(_, entry)| entry.deletion == Deletion::Live)
            .map(|(name, entry)| {
                let exposure = entry.exposure(public);
                let deployed = entry.deployed.as_ref();
                let machine = entry.machine.as_ref().map(|machine| Machine {
                    name: machine.name.clone(),
                    tags: (deployed.and_then(|deployed| deployed.machine_tags()))
                        .unwrap_or(&config.app_tags)
                        .clone(),
                    primary: (deployed.and_then(|deployed| deployed.primary_address()))
                        .map(str::to_string),
                });
                let workers = deployed.iter().flat_map(|deployed| &deployed.workers);
                let app = App {
                    machine,
                    services: (exposure.services.into_iter())
                        .map(|service| {
                            let tags = service.tags.unwrap_or_else(|| config.service_tags.clone());
                            (service.label, tags)
                        })
                        .collect(),
                    scripts: (workers.clone())
                        .filter_map(|worker| worker.script.clone())
                        .collect(),
                    outbound: deployed.map_or_else(Vec::new, |deployed| deployed.outbound.clone()),
                    gates: workers
                        .filter_map(|worker| {
                            let access = worker
                                .access
                                .as_ref()
                                .filter(|access| access.requires_caps)?;
                            let gate = Gate::of(access.policy.as_deref()?);
                            Some((worker.script.clone()?, gate))
                        })
                        .collect(),
                };
                (name.clone(), app)
            })
            .collect();
        Ok(tailnet_policy::render(Organism {
            node_name: config.hostname.clone(),
            node_tags: config.tags.clone(),
            api: config
                .api_service
                .clone()
                .zip(config.api_service_tags.clone()),
            apps,
        }))
    }
}
