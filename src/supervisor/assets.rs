//! Staging static asset bodies, content-addressed, and writing an
//! Artifact's assets into a Commit's project directory for `celld deploy`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, anyhow, bail};
use futures::{StreamExt as _, TryStreamExt as _};
use sha2::{Digest as _, Sha256};

use super::{Error, Supervisor};
use crate::artifact::assets::{self, Asset};
use crate::artifact::{self, Artifact};
use crate::state::{self, Claim};

/// How many asset bodies are checked or fetched from the bucket at once.
const CONCURRENCY: usize = 16;

/// How many missing digests a refused stage names.
const NAMED_MISSING: usize = 5;

impl Supervisor {
    /// Stores one asset body under its SHA-256 digest, which must match.
    /// Refused if it presents a Stack lease that isn't live, and abandoned
    /// the moment that lease stops being live.
    pub async fn stage_asset(
        &self,
        digest: &str,
        body: bytes::Bytes,
        claim: Option<Claim>,
    ) -> Result<(), Error> {
        if !assets::valid_digest(digest) {
            return Err(Error::Invalid(format!(
                "{digest:?} is not a lowercase hex SHA-256"
            )));
        }
        if body.len() as u64 > assets::MAX_FILE_BYTES {
            return Err(Error::Invalid(format!(
                "an asset is at most {} MiB",
                assets::MAX_FILE_BYTES / 1024 / 1024
            )));
        }
        let actual = hex(&Sha256::digest(&body));
        if actual != digest {
            return Err(Error::Invalid(format!(
                "the body's SHA-256 is {actual}, not {digest}"
            )));
        }
        let key = assets::key(digest);
        let stored = async {
            if self.bucket.size(&key).await? == Some(body.len() as u64) {
                return Ok(());
            }
            self.bucket.put(&key, body.to_vec()).await
        };
        let what = format!("asset {digest} was stored");
        state::fence(claim.as_ref(), &what, async {
            (stored.await)
                .with_context(|| format!("store asset {digest}"))
                .map_err(Error::Internal)
        })
        .await
    }

    /// The digests among `digests` whose bodies aren't staged, in order.
    pub async fn missing_assets(&self, digests: Vec<String>) -> Result<Vec<String>, Error> {
        if digests.len() > assets::MAX_FILES {
            return Err(Error::Invalid(format!(
                "at most {} digests at once",
                assets::MAX_FILES
            )));
        }
        if let Some(digest) = digests.iter().find(|digest| !assets::valid_digest(digest)) {
            return Err(Error::Invalid(format!(
                "{digest:?} is not a lowercase hex SHA-256"
            )));
        }
        let sizes = self.staged_sizes(digests.iter()).await?;
        Ok(digests
            .into_iter()
            .filter(|digest| sizes.get(digest).copied().flatten().is_none())
            .collect())
    }

    /// Checks that every asset body the Artifact names is staged with the
    /// size its manifest records, so a staged Artifact can be Committed.
    pub(super) async fn check_assets(&self, artifact: &Artifact) -> Result<(), Error> {
        let sizes = self
            .staged_sizes(artifact.assets.iter().map(|asset| &asset.sha256))
            .await?;
        let mut missing = Vec::new();
        for asset in &artifact.assets {
            match sizes.get(&asset.sha256).copied().flatten() {
                None => {
                    if !missing.contains(&asset.sha256.as_str()) {
                        missing.push(asset.sha256.as_str());
                    }
                }
                Some(size) if size != asset.size => {
                    return Err(Error::Invalid(format!(
                        "asset {} is {} bytes, but its staged body {} is {size}",
                        asset.path, asset.size, asset.sha256
                    )));
                }
                Some(_) => {}
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let named = missing[..missing.len().min(NAMED_MISSING)].join(", ");
        Err(Error::Conflict(format!(
            "{} asset bodies are not staged ({named}{}); stage each with PUT /artifacts/assets/{{sha256}}",
            missing.len(),
            if missing.len() > NAMED_MISSING {
                ", …"
            } else {
                ""
            },
        )))
    }

    /// Writes each of the Artifact's assets into the asset directory of the
    /// project in `dir`, checking every body against its digest.
    pub(super) async fn write_assets(&self, artifact: &Artifact, dir: &Path) -> anyhow::Result<()> {
        let directory = dir.join(assets::DIRECTORY);
        let mut by_digest: BTreeMap<String, Vec<Asset>> = BTreeMap::new();
        for asset in &artifact.assets {
            by_digest
                .entry(asset.sha256.clone())
                .or_default()
                .push(asset.clone());
        }
        futures::stream::iter(by_digest)
            .map(|(digest, files)| {
                let directory = directory.clone();
                async move {
                    let body = self
                        .bucket
                        .get(&assets::key(&digest))
                        .await
                        .with_context(|| format!("read asset {digest}"))?
                        .ok_or_else(|| anyhow!("asset body {digest} is no longer staged"))?;
                    if hex(&Sha256::digest(&body)) != digest {
                        bail!("staged asset body {digest} does not match its digest");
                    }
                    for file in files {
                        if body.len() as u64 != file.size {
                            bail!("asset {} is not {} bytes", file.path, file.size);
                        }
                        artifact::write(&directory.join(&file.path), &body)?;
                    }
                    Ok(())
                }
            })
            .buffer_unordered(CONCURRENCY)
            .try_collect()
            .await
    }

    /// The staged size of each distinct digest, `None` for one not staged.
    async fn staged_sizes<'a>(
        &self,
        digests: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<String, Option<u64>>, Error> {
        let distinct: BTreeSet<String> = digests.cloned().collect();
        futures::stream::iter(distinct)
            .map(|digest| async move {
                let size = self
                    .bucket
                    .size(&assets::key(&digest))
                    .await
                    .with_context(|| format!("check asset {digest}"))?;
                Ok::<_, anyhow::Error>((digest, size))
            })
            .buffer_unordered(CONCURRENCY)
            .try_collect()
            .await
            .map_err(Error::Internal)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
