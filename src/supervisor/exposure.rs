//! Where an App is exposed: its Tailscale Services and its public
//! hostnames, as each Worker of its acknowledged Commit says. A pending
//! Roll reserves the new names without publishing them. An App with a
//! legacy record from before per-Worker exposure keeps its recorded exposure.

use std::collections::{BTreeMap, HashSet};

use super::{Deletion, Entry, Error, Supervisor};
use crate::app::App;
use crate::config::{self, PublicConfig};
use crate::registry::Deployed;
use crate::tailscale::ServiceExposure;

/// An App's Tailscale Services, each with the tags it sets, and its
/// public hostnames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Exposure {
    pub services: Vec<ServiceExposure>,
    pub hostnames: Vec<String>,
}

impl Exposure {
    /// How `app` is exposed after `deployed`, its last Commit: as each of
    /// its Workers says. An App not yet Committed is exposed nowhere, but a
    /// legacy record, whose last Commit named no `defaultScript` or whose
    /// App sets the legacy exposure fields, is exposed as it was: under its
    /// own name and its Worker Services' with its tags, and at its public
    /// hostname resolved against `public`.
    pub fn of(app: &App, deployed: Option<&Deployed>, public: Option<&PublicConfig>) -> Self {
        if let Some(deployed) = deployed.filter(|deployed| deployed.default_script.is_some()) {
            let workers = deployed.workers.iter();
            return Self {
                services: (workers.clone())
                    .filter_map(|worker| {
                        let service = worker.service.as_ref()?;
                        Some(ServiceExposure {
                            label: worker.script.clone()?,
                            tags: service.tags.clone(),
                        })
                    })
                    .collect(),
                hostnames: (workers)
                    .filter_map(|worker| worker.public.as_ref())
                    .flat_map(|public| public.hostnames.iter().cloned())
                    .collect(),
            };
        }
        // REGISTRY-COMPAT (ADR 0013): remove from here to the end of the function once every
        // Registry record has a per-Worker Commit.
        let legacy = deployed.is_some()
            || app.tailscale.is_some()
            || app.public.is_some()
            || !app.worker_services.is_empty();
        if !legacy {
            return Self::default();
        }
        let tags = (app.tailscale.as_ref()).map(|tailscale| tailscale.tags.clone());
        Self {
            services: (app.service_labels())
                .map(|label| ServiceExposure {
                    label: label.to_string(),
                    tags: tags.clone(),
                })
                .collect(),
            hostnames: public
                .and_then(|public| public.hostname(app))
                .into_iter()
                .collect(),
        }
    }

    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.services.iter().map(|service| service.label.as_str())
    }

    /// Everything either exposes: what an App holds, so no other App takes
    /// it, while a Commit changing `self` to `other` deploys.
    fn joined(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        let labels: HashSet<&str> = self.labels().collect();
        let services = other.services.iter();
        (joined.services).extend(
            services
                .filter(|service| !labels.contains(service.label.as_str()))
                .cloned(),
        );
        let held: HashSet<&String> = self.hostnames.iter().collect();
        let hostnames = other.hostnames.iter();
        (joined.hostnames).extend(
            hostnames
                .filter(|hostname| !held.contains(hostname))
                .cloned(),
        );
        joined
    }
}

impl Entry {
    /// Publish only the acknowledged Commit's exposure.
    pub(super) fn exposure(&self, public: Option<&PublicConfig>) -> Exposure {
        Exposure::of(&self.app, self.deployed.as_ref(), public)
    }

    /// What the App holds: how it is exposed, and what a Commit under way
    /// adds.
    pub(super) fn holds(&self, public: Option<&PublicConfig>) -> Exposure {
        let current = Exposure::of(&self.app, self.deployed.as_ref(), public);
        match &self.exposing {
            Some(next) => current.joined(next),
            None => current,
        }
    }
}

/// Checks the exposure of each Worker of `commit` and returns it with its service tags deduplicated and its hostnames
/// normalized. Whether another App holds them is [`Supervisor::reserve_exposure`]'s
/// to check.
pub(super) fn checked(mut commit: Deployed) -> Result<Deployed, Error> {
    let mut hostnames = HashSet::new();
    for (index, worker) in commit.workers.iter_mut().enumerate() {
        if let Some(tags) = worker
            .service
            .as_mut()
            .and_then(|service| service.tags.as_mut())
        {
            let field = format!("workers[{index}].service.tags");
            config::check_tags(&field, tags).map_err(Error::Invalid)?;
            let mut seen = HashSet::new();
            tags.retain(|tag| seen.insert(tag.clone()));
        }
        for hostname in worker
            .public
            .iter_mut()
            .flat_map(|public| &mut public.hostnames)
        {
            let refused =
                |why: String| Error::Invalid(format!("workers[{index}].public.hostnames: {why}"));
            *hostname = config::dns_name(hostname)
                .ok_or_else(|| refused(format!("{hostname:?} is not a valid DNS name")))?;
            if !hostnames.insert(hostname.clone()) {
                return Err(refused(format!("{hostname} is listed twice")));
            }
        }
    }
    Ok(commit)
}

impl Supervisor {
    /// Validate and reserve the incoming Commit's exposure without changing ingress.
    pub(super) fn reserve_exposure(&self, name: &str, commit: &Deployed) -> Result<(), Error> {
        let public = self.public.as_ref().map(|public| public.config());
        let mut apps = self.apps.lock().unwrap();
        let entry = super::live_in(&apps, name)?;
        let next = Exposure::of(&entry.app, Some(commit), public);
        if next != entry.exposure(public) {
            self.check_exposure(&apps, name, commit, &next)?;
            apps.get_mut(name).expect("tracked").exposing = Some(next);
        }
        Ok(())
    }

    pub(super) fn release_exposure(&self, name: &str) {
        if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
            entry.exposing = None;
        }
    }

    fn check_exposure(
        &self,
        apps: &BTreeMap<String, Entry>,
        name: &str,
        commit: &Deployed,
        next: &Exposure,
    ) -> Result<(), Error> {
        let field = |label: &str| {
            let index =
                (commit.workers.iter()).position(|worker| worker.script.as_deref() == Some(label));
            index.map_or("workers".to_string(), |index| format!("workers[{index}]"))
        };
        let api_service = (self.tailscale.as_ref()).and_then(|tailscale| tailscale.api_service());
        for ServiceExposure { label, tags } in &next.services {
            if tags.is_some() && self.tailscale.is_none() {
                return Err(Error::Invalid(format!(
                    "{}.service.tags: Tailscale is not enabled on this Organism, so Worker {label} can't set service tags",
                    field(label)
                )));
            }
            if Some(label.as_str()) == api_service {
                return Err(Error::Conflict(format!(
                    "{}.service: svc:{label} is this Organism's API Service; choose another script name",
                    field(label)
                )));
            }
        }
        let public = self.public.as_ref().map(|public| public.config());
        if let Some(hostname) = next.hostnames.first() {
            let Some(public) = public else {
                return Err(Error::Invalid(format!(
                    "public: public hostnames are not enabled on this Organism, so App {name} can't have {hostname}"
                )));
            };
            for hostname in &next.hostnames {
                public.check_hostname(hostname).map_err(|why| {
                    Error::Invalid(why.replacen("public.hostname", "public.hostnames", 1))
                })?;
            }
        }
        let others = (apps.values()).filter(|entry| entry.app.name != name);
        for other in others {
            let holds = other.holds(public);
            let labels: HashSet<&str> = holds.labels().collect();
            let taken =
                (next.labels()).find(|label| *label == other.app.name || labels.contains(label));
            if let Some(label) = taken {
                return Err(Error::Conflict(format!(
                    "{}.service: svc:{label}, which is already App {}'s, can't be this Worker's; choose another script name",
                    field(label),
                    other.app.name
                )));
            }
            let live = matches!(other.deletion, Deletion::Live | Deletion::Active);
            let hostnames: HashSet<&String> = holds.hostnames.iter().collect();
            let taken =
                (next.hostnames.iter()).find(|hostname| live && hostnames.contains(hostname));
            if let Some(hostname) = taken {
                let deleting = match other.deletion {
                    Deletion::Live => "",
                    _ => ", which is still being deleted",
                };
                return Err(Error::Conflict(format!(
                    "public.hostnames: {hostname} is a public hostname of App {}{deleting}",
                    other.app.name
                )));
            }
        }
        Ok(())
    }
}
