//! The Registry: one record per App under `_organism/apps/` in the bucket,
//! so a restarted daemon, or a fresh host, can rebuild the Organism from the
//! bucket alone (ADR 0006).

use anyhow::Context;
use futures::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutPayload};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::bucket::Bucket;
use crate::lease;

/// `_` never appears in an App name, so no Prefix collides with this one.
const APPS: &str = "_organism/apps";

/// One App's record.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub app: App,
    /// The Version of the App's last Commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The id of the App token the Version's Deployment carries, when its
    /// Commit brokered secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Orders Apps by creation across restarts, so the App created last
    /// keeps winning a Host that several claim.
    #[serde(default)]
    pub created: u64,
    /// A tombstone: the App's delete began, so a restarted daemon finishes
    /// it instead of starting the App's Nodes against a half-deleted Prefix.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
}

#[derive(Clone)]
pub struct Registry {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
}

impl Registry {
    /// The fence every bucket write of organismd's runs under.
    pub fn fence(&self) -> &CancellationToken {
        self.bucket.fence()
    }

    pub fn new(bucket: Bucket) -> Self {
        Self { bucket }
    }

    /// Writes the App's record, replacing any earlier one.
    pub async fn put(&self, record: &Record) -> anyhow::Result<()> {
        let app = &record.app;
        let body = serde_json::to_vec_pretty(record)?;
        lease::guard(self.bucket.fence(), async {
            self.bucket
                .store()
                .put(&record_path(&app.name), PutPayload::from(body))
                .await?;
            Ok(())
        })
        .await
        .with_context(|| format!("write App {} to the Registry", app.name))
    }

    pub async fn remove(&self, name: &str) -> anyhow::Result<()> {
        lease::guard(self.bucket.fence(), async {
            match self.bucket.store().delete(&record_path(name)).await {
                Err(error) if !matches!(error, object_store::Error::NotFound { .. }) => {
                    Err(error.into())
                }
                _ => Ok(()),
            }
        })
        .await
        .with_context(|| format!("remove App {name} from the Registry"))
    }

    /// Every record in the Registry. A record that no longer reads as a valid
    /// App is reported and skipped, so one bad record can't keep the rest of
    /// the Organism down.
    pub async fn load(&self) -> anyhow::Result<Vec<Record>> {
        let store = self.bucket.store();
        let records: Vec<_> = store
            .list(Some(&Path::from(APPS)))
            .try_collect()
            .await
            .context("list the Registry")?;
        let mut apps = Vec::with_capacity(records.len());
        for record in records {
            let read = async { store.get(&record.location).await?.bytes().await };
            let body = read
                .await
                .with_context(|| format!("read {}", record.location))?;
            let parsed = serde_json::from_slice::<Record>(&body)
                .map_err(|error| error.to_string())
                .and_then(|parsed| {
                    let app = parsed.app.validated()?;
                    match record_path(&app.name) == record.location {
                        true => Ok(Record { app, ..parsed }),
                        false => Err(format!("it names App {}", app.name)),
                    }
                });
            match parsed {
                Ok(parsed) => apps.push(parsed),
                Err(error) => {
                    eprintln!(
                        "organismd: skipping Registry record {}: {error}",
                        record.location
                    );
                }
            }
        }
        Ok(apps)
    }
}

fn record_path(name: &str) -> Path {
    Path::from(format!("{APPS}/{name}.json"))
}
