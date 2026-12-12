//! Minimal S3 adapter for the daemon's Bucket lease implementation.
use std::sync::Arc;

use object_store::path::Path;
use object_store::{Error, ObjectStore, UpdateVersion};

#[derive(Clone)]
pub struct Bucket(pub Arc<dyn ObjectStore>);

impl Bucket {
    pub fn store(&self) -> &Arc<dyn ObjectStore> {
        &self.0
    }

    pub async fn get_versioned(
        &self,
        key: &Path,
    ) -> anyhow::Result<Option<(Vec<u8>, UpdateVersion)>> {
        let Some(object) = get(self.store(), key).await? else {
            return Ok(None);
        };
        anyhow::ensure!(object.meta.e_tag.is_some(), "Bucket lease has no ETag");
        anyhow::ensure!(object.meta.size <= 4096, "invalid Bucket lease length");
        let version = UpdateVersion {
            e_tag: object.meta.e_tag.clone(),
            version: object.meta.version.clone(),
        };
        let bytes = object.bytes().await?.to_vec();
        // The migration may not be able to diagnose malformed Bucket metadata;
        // don't replace an ambiguous lease even though the daemon allows it.
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Record {
            holder: String,
            expires_at: u64,
        }
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Bucket lease record"))?;
        anyhow::ensure!(
            !record.holder.is_empty() && record.expires_at <= i64::MAX as u64,
            "invalid Bucket lease record"
        );
        Ok(Some((bytes, version)))
    }
}

pub async fn get(
    store: &dyn ObjectStore,
    key: &Path,
) -> object_store::Result<Option<object_store::GetResult>> {
    match store.get(key).await {
        Ok(object) => Ok(Some(object)),
        Err(Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn lost_race(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Error>(),
        Some(Error::AlreadyExists { .. } | Error::Precondition { .. })
    )
}
