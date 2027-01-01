//! Which Durable Objects of a class the bucket holds.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::TryStreamExt as _;
use object_store::ObjectStore as _;
use object_store::path::Path;
use sha2::{Digest as _, Sha256};
use tokio::time::timeout;

use crate::bucket::Bucket;
use crate::supervisor::Supervisor;
use crate::token;
use crate::workerd::config::copier::REHEARSAL_KEY;

/// How long the App waits for the rehearsal's objects to be deleted.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The name workerd keeps the objects of the namespace `unique_key` under.
fn namespace_hash(unique_key: &str) -> String {
    let mut hash = Sha256::new();
    for part in ["workerd cluster namespace v1", "", unique_key] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(&hash.finalize()[..16])
}

/// Where App `app` keeps the objects of the namespace `unique_key`, each below
/// its ID.
pub(super) fn namespace_root(app: &str, unique_key: &str) -> String {
    format!("{app}/v1/do/{}/", namespace_hash(unique_key))
}

impl Supervisor {
    /// Deletes what the rehearsals of App `app`'s imports left in its Prefix.
    /// Call it only once no copier runs. Nothing depends on it, and the end of
    /// the next import or discard tries again.
    pub(super) async fn delete_rehearsal(&self, app: &str) {
        let deleted = async {
            let credentials = self.storage.credentials();
            let bucket = credentials.prefix_bucket(app, &self.bucket)?;
            let root = format!("{app}/v1/do/{}", namespace_hash(REHEARSAL_KEY));
            bucket.delete_prefix(&root).await
        };
        // The App waits for this.
        let why = match timeout(CLEANUP_TIMEOUT, deleted).await {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => "the bucket didn't answer in time".to_owned(),
        };
        eprintln!("organismd: could not delete what an import of App {app} tried out: {why}");
    }
}

/// The IDs of the objects that App `app`'s Prefix in `bucket` names, in order,
/// each with the bytes that its files take there, which are compressed.
/// One may hold nothing: workerd leaves files of a deleted object. Complete
/// only once no Instance of the App runs.
pub(super) async fn objects(
    bucket: &Bucket,
    app: &str,
    unique_key: &str,
) -> anyhow::Result<BTreeMap<String, u64>> {
    let root = namespace_root(app, unique_key);
    let mut listed = bucket.store().list(Some(&Path::parse(&root)?));
    let mut ids = BTreeMap::new();
    while let Some(object) = (listed.try_next().await).with_context(|| format!("list {root}"))? {
        let key = object.location.as_ref();
        let id = (key.strip_prefix(&root)).and_then(|key| Some(key.split_once('/')?.0));
        let id = id.with_context(|| format!("{key:?} belongs to no Durable Object"))?;
        ensure!(
            token::is_sha256_hex(id),
            "{key:?} belongs to no Durable Object"
        );
        match ids.get_mut(id) {
            Some(bytes) => *bytes += object.size,
            None => {
                ids.insert(id.to_owned(), object.size);
            }
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_is_named_as_workerd_names_it() {
        // tools/organism-migrate/tests/export.rs saw workerd read these.
        for (unique_key, hash) in [
            (
                "cells:v1:17:migration-fixture:Fixture",
                "9yr3i95B82Kb-OLehEuISQ",
            ),
            ("organism:d1", "fxgD4ldA2KgH0CAMzGduuA"),
            (REHEARSAL_KEY, "CxhjhVQkYLtf1UuB0LGIEQ"),
        ] {
            assert_eq!(namespace_hash(unique_key), hash);
        }
    }
}
