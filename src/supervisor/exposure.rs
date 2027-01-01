//! Where an App is exposed: its Tailscale Services and its public
//! hostnames, as each Worker of its acknowledged Commit says. A pending
//! Roll reserves the new names without publishing them. An App with a
//! legacy record from before per-Worker exposure keeps its recorded exposure.

use std::collections::{BTreeMap, HashSet};

use super::{Deletion, Entry, Error, Supervisor};
use crate::app::App;
use crate::config::{self, PublicConfig};
use crate::registry::{Deployed, Machine};
use crate::tailscale::{ServiceExposure, same_tags};

/// An App's Tailscale Services, each with the tags it sets, and its
/// public hostnames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Exposure {
    pub services: Vec<ServiceExposure>,
    /// The name of its machine, the address of its Primary Worker, which then
    /// has no Service (ADR 0035).
    pub machine: Option<String>,
    pub hostnames: Vec<String>,
}

impl Exposure {
    /// How `app` is exposed after `deployed`, its last Commit: as each of
    /// its Workers says. An App not yet Committed is exposed nowhere, but a
    /// legacy record, whose last Commit named no `defaultScript` or whose
    /// App sets the legacy exposure fields, is exposed as it was: under its
    /// own name and its Worker Services' with its tags, and at its public
    /// hostname resolved against `public`. The Primary Worker of an App with
    /// a `machine` is exposed on that alone.
    pub fn of(
        app: &App,
        deployed: Option<&Deployed>,
        machine: Option<&Machine>,
        public: Option<&PublicConfig>,
    ) -> Self {
        if let Some(deployed) = deployed.filter(|deployed| deployed.default_script.is_some()) {
            let workers = deployed.workers.iter();
            let on_machine = machine.and_then(|_| deployed.primary_address());
            return Self {
                services: (workers.clone())
                    .filter(|worker| on_machine.is_none() || worker.script.as_deref() != on_machine)
                    .filter_map(|worker| {
                        let service = worker.service.as_ref()?;
                        Some(ServiceExposure {
                            label: worker.script.clone()?,
                            tags: service.tags.clone(),
                        })
                    })
                    .collect(),
                machine: machine.map(|machine| machine.name.clone()),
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
            machine: None,
            hostnames: public
                .and_then(|public| public.hostname(app))
                .into_iter()
                .collect(),
        }
    }

    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.services.iter().map(|service| service.label.as_str())
    }

    /// Every name it takes on the tailnet: its Services' labels and its
    /// machine's name, which share one namespace.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.labels().chain(self.machine.as_deref())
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
        joined.machine = joined.machine.or_else(|| other.machine.clone());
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
        let machine = self.machine.as_ref();
        Exposure::of(&self.app, self.deployed.as_ref(), machine, public)
    }

    /// What the App holds: how it is exposed, and what a Commit under way
    /// adds.
    pub(super) fn holds(&self, public: Option<&PublicConfig>) -> Exposure {
        let current = self.exposure(public);
        match &self.exposing {
            Some(next) => current.joined(next),
            None => current,
        }
    }
}

/// Checks `tags`, which `field` holds, and deduplicates them.
fn check_tags(field: &str, tags: &mut Vec<String>) -> Result<(), Error> {
    config::check_tags(field, tags).map_err(Error::Invalid)?;
    let mut seen = HashSet::new();
    tags.retain(|tag| seen.insert(tag.clone()));
    Ok(())
}

/// Checks the exposure of each Worker of `commit`, and its App's tags, and
/// returns it with the tags deduplicated and its hostnames normalized.
/// Whether another App holds them is [`Supervisor::reserve_exposure`]'s to
/// check.
pub(super) fn checked(mut commit: Deployed) -> Result<Deployed, Error> {
    let mut hostnames = HashSet::new();
    if let Some(tags) = commit.app_tags.as_mut() {
        check_tags("appTags", tags)?;
    }
    for (index, worker) in commit.workers.iter_mut().enumerate() {
        if let Some(tags) = worker
            .service
            .as_mut()
            .and_then(|service| service.tags.as_mut())
        {
            check_tags(&format!("workers[{index}].service.tags"), tags)?;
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
    /// The machine of App `name` once `commit` deploys: the `recorded` one,
    /// or for an App's `first` Commit with `tailscale.appMachines` on a new
    /// one, named after the Primary Worker's script, or after the App when
    /// that Worker has no address. A machine keeps its name, so a Commit that
    /// asks for another is refused, as is one whose tags it can't take.
    pub(super) fn commit_machine(
        &self,
        name: &str,
        recorded: Option<&Machine>,
        first: bool,
        commit: &Deployed,
    ) -> Result<Option<Machine>, Error> {
        let app_tags = commit.app_tags.as_ref();
        if app_tags.is_some() && self.tailscale.is_none() {
            return Err(Error::Invalid(format!(
                "appTags: Tailscale is not enabled on this Organism, so App {name} can't set tags"
            )));
        }
        if recorded.is_none() && !(first && self.app_machines) {
            if app_tags.is_some() {
                return Err(Error::Invalid(format!(
                    "appTags: App {name} has no machine on the tailnet to carry them; an App gets one at its first Commit, on an Organism with tailscale.appMachines on"
                )));
            }
            return Ok(None);
        }
        let wanted = commit.primary_address().unwrap_or(name);
        if let Some(machine) = recorded.filter(|machine| machine.name != wanted) {
            return Err(Error::Conflict(format!(
                "App {name}'s machine on the tailnet is named {}, and this Commit would name it {wanted}, which organismd can't do yet; keep defaultScript and whether that Worker has a service as they are, or delete the App, remove its machine from the tailnet and deploy it again",
                machine.name
            )));
        }
        let own_tag = |tags| (self.tailscale.as_ref())?.own_tag(tags);
        let organisms = |tag: &str| {
            format!(
                "{tag} is a tag of organismd itself, which App {name}'s machine can't take; choose another"
            )
        };
        if let Some(tag) = app_tags.and_then(|tags| own_tag(tags)) {
            return Err(Error::Invalid(format!("appTags: {}", organisms(tag))));
        }
        if let Some(tags) = commit.primary_tags() {
            let index = (commit.workers.iter())
                .position(|worker| worker.script == commit.default_script)
                .unwrap_or_default();
            let refused =
                |why: String| Error::Invalid(format!("workers[{index}].service.tags: {why}"));
            // Its address is the machine's, so `check_exposure` doesn't see it.
            if self.tailscale.is_none() {
                return Err(refused(format!(
                    "Tailscale is not enabled on this Organism, so Worker {wanted} can't set service tags"
                )));
            }
            if let Some(tag) = own_tag(tags) {
                return Err(refused(organisms(tag)));
            }
            if let Some(app_tags) = app_tags.filter(|app_tags| !same_tags(app_tags, tags)) {
                return Err(refused(format!(
                    "this Worker is served by App {name}'s own machine, whose tags appTags sets to {}, not {}; set one of them, or give both the same tags",
                    app_tags.join(", "),
                    tags.join(", ")
                )));
            }
        }
        Ok(Some(Machine {
            name: wanted.to_string(),
        }))
    }

    /// Validate and reserve the incoming Commit's exposure, with the
    /// `machine` its App then has, without changing ingress.
    pub(super) fn reserve_exposure(
        &self,
        name: &str,
        commit: &Deployed,
        machine: Option<&Machine>,
    ) -> Result<(), Error> {
        let public = self.public.as_ref().map(|public| public.config());
        let mut apps = self.apps.lock().unwrap();
        let entry = super::live_in(&apps, name)?;
        let next = Exposure::of(&entry.app, Some(commit), machine, public);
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
        if let Some(machine) = &next.machine {
            let taken = if Some(machine.as_str()) == api_service {
                Some("this Organism's API Service")
            } else if (self.tailscale.as_ref())
                .is_some_and(|tailscale| tailscale.hostname().eq_ignore_ascii_case(machine))
            {
                Some("this Organism's Tailnet node")
            } else if next.labels().any(|label| label == machine) {
                Some("the Tailscale Service of another Worker of this App")
            } else {
                None
            };
            if let Some(holder) = taken {
                return Err(Error::Conflict(format!(
                    "{}: App {name}'s machine would be named {machine} on the tailnet, which is {holder}; choose another name",
                    field(machine)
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
            let names: HashSet<&str> = holds.names().collect();
            let taken = (next.names()).find(|name| *name == other.app.name || names.contains(name));
            if let Some(label) = taken {
                let machine = Some(label);
                if holds.machine.as_deref() == machine || next.machine.as_deref() == machine {
                    return Err(Error::Conflict(format!(
                        "{}: the tailnet name {label} is already App {}'s, so App {name} can't have it; choose another script name",
                        field(label),
                        other.app.name
                    )));
                }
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
