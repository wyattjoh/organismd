//! The limits on the size of a requested Commit (ADR 0027).
//!
//! They bound what one request costs organismd, so they apply only to a
//! Commit as it is requested. A recorded Commit is never held to them: a
//! restore, a crash restart or a settings Roll of an App over a limit
//! deploys it as it is.

use super::{CommitWorker, Error, WorkerPublic};
use crate::registry::Deployed;

const MAX_WORKERS: usize = 64;
const MAX_SERVICES: usize = 64;
const MAX_PUBLIC_HOSTNAMES: usize = 64;
const MAX_TAGS_PER_SERVICE: usize = 16;
/// The names and values of a Commit's vars, times its Workers.
const MAX_EXPANDED_VARS_BYTES: usize = 8 * 1024 * 1024;
/// A Commit's Artifacts as they are stored, each once for every Worker that
/// names it: the App Config embeds each Worker's modules on their own.
const MAX_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

/// Refuses a requested `commit` over a limit, naming the field and the limit.
/// It only counts, so it comes before every other check. The Artifacts are
/// left to [`check_artifacts`], as they are read.
pub(super) fn check(commit: &Deployed) -> Result<(), Error> {
    let workers = &commit.workers;
    // Before the Worker count, which would otherwise always refuse first.
    let services = (workers.iter())
        .filter(|worker| worker.service.is_some())
        .count();
    at_most(services, MAX_SERVICES, "workers[].service", "Services")?;
    at_most(workers.len(), MAX_WORKERS, "workers", "Workers")?;
    let hostnames = (workers.iter())
        .filter_map(|worker| worker.public.as_ref())
        .map(|WorkerPublic { hostnames }| hostnames.len())
        .sum();
    at_most(
        hostnames,
        MAX_PUBLIC_HOSTNAMES,
        "workers[].public.hostnames",
        "public hostnames",
    )?;
    for (index, worker) in workers.iter().enumerate() {
        if tag_count(worker) > MAX_TAGS_PER_SERVICE {
            return Err(Error::Invalid(format!(
                "workers[{index}].service.tags: a Service takes at most {MAX_TAGS_PER_SERVICE} tags, not {}",
                tag_count(worker)
            )));
        }
    }
    let app_tags = commit.app_tags.as_ref().map_or(0, Vec::len);
    if app_tags > MAX_TAGS_PER_SERVICE {
        return Err(Error::Invalid(format!(
            "appTags: an App takes at most {MAX_TAGS_PER_SERVICE} tags, not {app_tags}"
        )));
    }
    // An asset-only Worker takes no vars, but only its Artifact, not loaded
    // yet, says it is one, so every Worker counts.
    let vars: usize = (commit.vars.iter())
        .map(|(name, value)| name.len() + value.len())
        .sum();
    let expanded = vars.saturating_mul(workers.len());
    if expanded > MAX_EXPANDED_VARS_BYTES {
        return Err(Error::Invalid(format!(
            "vars: a Commit takes at most {MAX_EXPANDED_VARS_BYTES} bytes of vars counted once for each of its Workers, not {expanded} ({vars} bytes for each of {} Workers)",
            workers.len()
        )));
    }
    Ok(())
}

/// Refuses a requested Commit whose first Workers' Artifacts, already `bytes`
/// long together, are over the limit.
pub(super) fn check_artifacts(bytes: usize) -> Result<(), Error> {
    if bytes > MAX_ARTIFACT_BYTES {
        return Err(Error::Invalid(format!(
            "workers[].artifact: a Commit takes at most {MAX_ARTIFACT_BYTES} bytes of Artifacts, counted once for each Worker that names one"
        )));
    }
    Ok(())
}

fn at_most(count: usize, limit: usize, field: &str, what: &str) -> Result<(), Error> {
    if count > limit {
        return Err(Error::Invalid(format!(
            "{field}: a Commit takes at most {limit} {what}, not {count}"
        )));
    }
    Ok(())
}

fn tag_count(worker: &CommitWorker) -> usize {
    let tags = (worker.service.as_ref()).and_then(|service| service.tags.as_ref());
    tags.map_or(0, Vec::len)
}
