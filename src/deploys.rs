//! An App's deploy history: the document organismd keeps at
//! `_organism/deploys/<app>.json`, and what an entry is made of (ADR 0031).

use std::collections::{BTreeMap, BTreeSet};

use object_store::path::Path;
use serde::{Deserialize, Serialize};

use crate::registry::Record;
use crate::supervisor::{WorkerRole, worker_views};

const DEPLOYS: &str = "_organism/deploys";
const FORMAT: u64 = 1;
/// How many entries a history keeps.
const KEPT: usize = 50;

pub fn path(app: &str) -> Path {
    Path::from(format!("{DEPLOYS}/{app}.json"))
}

/// One Worker as a deploy left it.
#[derive(Clone, Deserialize, Serialize)]
pub struct DeployedWorker {
    pub script: String,
    pub role: WorkerRole,
    pub artifact: String,
}

/// The git commit a deploy was made from, as the deploying side reported it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

const MAX_REPOSITORY_BYTES: usize = 2048;

impl Source {
    /// Why it can't be recorded. It names the field and never its value,
    /// which may hold a credential.
    pub fn refused(&self) -> Option<&'static str> {
        let hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if !matches!(self.commit.len(), 40 | 64) || !self.commit.bytes().all(hex) {
            return Some("source.commit: it is 40 or 64 lowercase hex digits");
        }
        if self
            .repository
            .as_deref()
            .is_some_and(|url| !plain_https(url))
        {
            return Some(
                "source.repository: it is an https URL with a host and no user, password, query or fragment, at most 2048 bytes",
            );
        }
        None
    }
}

/// Whether `url` is an https URL with nothing that could hold a credential.
/// The parser forgives much, so the text is checked first.
fn plain_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    url.len() <= MAX_REPOSITORY_BYTES
        && !authority.is_empty()
        && !authority.contains('@')
        && !url.contains(['?', '#', '\\'])
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && reqwest::Url::parse(url).is_ok_and(|url| url.has_host())
}

/// One deploy. Built field by field, never from a serialized
/// [`crate::registry::Deployed`], whose vars and Access programs must not
/// reach the history.
#[derive(Clone, Deserialize, Serialize)]
pub struct Deploy {
    /// Unix milliseconds.
    pub time: u64,
    pub generation: u64,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    pub workers: Vec<DeployedWorker>,
    /// The scripts added, removed or given another Artifact.
    pub changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Added at a restart for a deploy whose entry was never written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
}

/// Each script's Artifact.
pub type Artifacts = BTreeMap<String, String>;

/// The Artifacts of the Commit `record` holds, if it holds one.
pub fn artifacts(record: &Record) -> Option<Artifacts> {
    let commit = record.deployed.as_ref()?;
    Some(
        worker_views(&record.app.name, commit)
            .into_iter()
            .map(|worker| (worker.script, worker.artifact))
            .collect(),
    )
}

impl Deploy {
    /// The entry of the Commit `record` holds, with nothing yet `changed`.
    pub fn of(record: &Record, time: u64) -> Self {
        let managed_by = record.managed_by.as_ref();
        let workers = (record.deployed.iter())
            .flat_map(|commit| worker_views(&record.app.name, commit))
            .map(|worker| DeployedWorker {
                script: worker.script,
                role: worker.role,
                artifact: worker.artifact,
            })
            .collect();
        Self {
            time,
            generation: record.generation,
            version: record.version.clone().unwrap_or_default(),
            stack: managed_by.map(|managed| managed.stack.clone()),
            stage: managed_by.map(|managed| managed.stage.clone()),
            workers,
            changed: Vec::new(),
            source: None,
            recovered: false,
        }
    }

    fn artifacts(&self) -> Artifacts {
        (self.workers.iter())
            .map(|worker| (worker.script.clone(), worker.artifact.clone()))
            .collect()
    }
}

#[derive(Deserialize, Serialize)]
pub struct Document {
    format: u64,
    /// The App incarnation the entries belong to.
    pub created: u64,
    /// Newest first.
    pub entries: Vec<Deploy>,
}

/// Why a stored document can't be read. It is never overwritten.
#[derive(Debug)]
pub enum Unreadable {
    Newer(u64),
    Invalid(serde_json::Error),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer(format) => write!(
                f,
                "it is of a newer format ({format}) than this organismd reads"
            ),
            Self::Invalid(error) => write!(f, "it does not decode: {error}"),
        }
    }
}

impl std::error::Error for Unreadable {}

impl Document {
    pub fn new(created: u64) -> Self {
        Self {
            format: FORMAT,
            created,
            entries: Vec::new(),
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Unreadable> {
        #[derive(Deserialize)]
        struct Format {
            format: u64,
        }
        let Format { format } = serde_json::from_slice(bytes).map_err(Unreadable::Invalid)?;
        if format > FORMAT {
            return Err(Unreadable::Newer(format));
        }
        serde_json::from_slice(bytes).map_err(Unreadable::Invalid)
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a deploy history serializes")
    }

    pub fn newest_generation(&self) -> Option<u64> {
        self.entries.first().map(|entry| entry.generation)
    }

    /// Adds a Commit's `deploy`, unless its generation is there already, as
    /// after a write whose answer was lost. `before` is what the Commit
    /// replaced, for a history with no entry yet. Whether it was added.
    pub fn add(&mut self, mut deploy: Deploy, before: Option<&Artifacts>) -> bool {
        if (self.entries.iter()).any(|entry| entry.generation == deploy.generation) {
            return false;
        }
        let newest = self.entries.first().map(Deploy::artifacts);
        deploy.changed = changed(newest.as_ref().or(before), &deploy.artifacts());
        self.entries.insert(0, deploy);
        self.entries.truncate(KEPT);
        true
    }

    /// Adds `deploy`, the App's Commit as a restart found it, when the newest
    /// entry names other Artifacts. A history with no entry says nothing
    /// about what was lost. Whether it was added.
    pub fn recover(&mut self, mut deploy: Deploy) -> bool {
        let newest = self.entries.first().map(Deploy::artifacts);
        if newest.is_none_or(|newest| newest == deploy.artifacts()) {
            return false;
        }
        deploy.recovered = true;
        self.add(deploy, None)
    }
}

fn changed(before: Option<&Artifacts>, after: &Artifacts) -> Vec<String> {
    let none = Artifacts::new();
    let before = before.unwrap_or(&none);
    (before.keys().chain(after.keys()))
        .filter(|script| before.get(*script) != after.get(*script))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deploy(generation: u64, workers: &[(&str, &str)]) -> Deploy {
        Deploy {
            time: 0,
            generation,
            version: String::new(),
            stack: None,
            stage: None,
            workers: (workers.iter())
                .map(|(script, artifact)| DeployedWorker {
                    script: script.to_string(),
                    role: WorkerRole::Member,
                    artifact: artifact.to_string(),
                })
                .collect(),
            changed: Vec::new(),
            source: None,
            recovered: false,
        }
    }

    #[test]
    fn changed_compares_with_the_entry_before_else_the_commit_replaced() {
        let before = deploy(0, &[("a", "1"), ("gone", "1")]).artifacts();
        let mut document = Document::new(1);
        assert!(document.add(deploy(1, &[("a", "1"), ("new", "1")]), Some(&before)));
        assert_eq!(document.entries[0].changed, ["gone", "new"]);
        assert!(document.add(deploy(2, &[("a", "2")]), None));
        assert_eq!(document.entries[0].changed, ["a", "new"]);
        assert!(
            !document.add(deploy(2, &[("a", "3")]), None),
            "written already"
        );
    }

    #[test]
    fn recovers_only_other_artifacts_over_an_entry() {
        let mut document = Document::new(1);
        assert!(!document.recover(deploy(3, &[("a", "1")])));
        document.add(deploy(1, &[("a", "1")]), None);
        assert!(!document.recover(deploy(3, &[("a", "1")])));
        assert!(document.recover(deploy(3, &[("a", "2")])));
        assert!(document.entries[0].recovered);
    }
}
