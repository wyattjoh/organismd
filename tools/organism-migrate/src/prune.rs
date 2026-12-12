//! Read-only planning for exact celld LTX keys. There is intentionally no delete adapter.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Args;
use futures::TryStreamExt as _;
use object_store::path::Path as Key;
use object_store::{Attribute, GetOptions, ObjectStore};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::export::{Inventory, legacy_ltx_key};
use crate::import::export_file;

const MAX_ALLOWLIST: u64 = 16 * 1024 * 1024;

#[derive(Args)]
#[group(skip)]
pub struct Input {
    /// Independently approved SHA-256 of the private Export's prune.json.
    #[arg(long)]
    allowlist_sha256: String,
    /// Confirm the exact plan SHA-256 printed by a successful preview. Applying is unsupported.
    #[arg(long, requires = "stopped_and_sealed")]
    confirm: Option<String>,
    /// Attest that organismd, both runtimes and all external writers are stopped, and celld is sealed.
    #[arg(long)]
    stopped_and_sealed: bool,
}

pub(crate) struct Scope<'a> {
    pub endpoint: &'a str,
    pub bucket: &'a str,
    pub region: &'a str,
    pub app: &'a str,
    pub manifest_sha256: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Allowlist {
    format: u32,
    endpoint: String,
    bucket: String,
    region: String,
    app: String,
    manifest_sha256: String,
    objects: Vec<Original>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Original {
    key: String,
    sha256: String,
    size: u64,
    etag: String,
    last_modified: String,
    content_type: Option<String>,
    litestream_timestamp: Option<String>,
}

pub(crate) struct Plan {
    keys: Vec<Key>,
    sha256: String,
}

impl Plan {
    pub async fn load(
        input: &Input,
        scope: Scope<'_>,
        registry: (String, &str, &str),
        scripts: &BTreeSet<&str>,
        dir: &File,
        store: &dyn ObjectStore,
        source: &Inventory,
    ) -> Result<Self> {
        let mut bytes = Vec::new();
        export_file(dir, "prune.json")?
            .take(MAX_ALLOWLIST + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_ALLOWLIST,
            "prune allowlist exceeds size limit"
        );
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == input.allowlist_sha256,
            "prune allowlist checksum mismatch"
        );
        let allowlist: Allowlist = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid prune allowlist"))?;
        ensure!(
            allowlist.format == 1
                && allowlist.app == scope.app
                && allowlist.bucket == scope.bucket
                && allowlist.endpoint == scope.endpoint
                && allowlist.region == scope.region
                && allowlist.manifest_sha256 == scope.manifest_sha256,
            "prune allowlist format, storage scope or checked Export mismatch"
        );
        ensure!(!allowlist.objects.is_empty(), "empty prune allowlist");
        let mut expected = BTreeMap::new();
        for (index, original) in allowlist.objects.into_iter().enumerate() {
            let key = Key::parse(&original.key).context("invalid prune allowlist key")?;
            ensure!(
                key.as_ref() == original.key && legacy_ltx_key(&key, scope.app),
                "prune allowlist key is not canonical celld LTX for this App: {:?}",
                original.key
            );
            ensure!(
                expected.insert(key, (index, original)).is_none(),
                "duplicate prune allowlist key"
            );
        }
        for key in source.keys().filter(|key| legacy_ltx_key(key, scope.app)) {
            ensure!(
                expected.contains_key(key),
                "unexplained legacy LTX key: {:?}",
                key.as_ref()
            );
        }
        let mut missing = Vec::new();
        for (key, (index, original)) in &expected {
            let file = format!("prune-{index:08}.ltx");
            original
                .check_backup(
                    export_file(dir, &file).with_context(|| format!("read raw backup {file}"))?,
                )
                .with_context(|| format!("raw backup {file} for {:?}", key.as_ref()))?;
            if source.contains_key(key) {
                original
                    .check_source(store, key, source)
                    .await
                    .with_context(|| format!("check legacy LTX {:?}", key.as_ref()))?;
            } else {
                missing.push(key.as_ref());
            }
        }
        ensure!(
            missing.is_empty(),
            "partial legacy LTX inventory; missing checked keys {missing:?}; restore verified originals and recheck (no resume or delete)"
        );
        let keys = expected.into_keys().collect::<Vec<_>>();
        // The independently pinned bytes cover the exact key, predecessor and
        // recovery data, plus the endpoint, Bucket, App and Export. The stub
        // hash and both ETags also bind the plan to this Registry handoff.
        let plan = serde_json::to_vec(&(
            "organism-prune-preview-v1",
            &input.allowlist_sha256,
            registry,
            scripts,
        ))?;
        Ok(Self {
            keys,
            sha256: format!("{:x}", Sha256::digest(&plan)),
        })
    }

    pub fn report(&self, input: &Input) -> Result<()> {
        if let Some(confirmation) = &input.confirm {
            ensure!(
                confirmation == &self.sha256,
                "confirmation does not match the checked prune plan SHA-256"
            );
            // A content ETag is not an object generation. An If-Match DELETE
            // can remove a same-ETag replacement, and the cooperative Bucket
            // lease cannot fence requests already delivered to storage.
            bail!(
                "prune apply unsupported: no verified generation-conditional single-key DELETE; no Bucket lease taken and no objects deleted"
            );
        }
        println!("dry run: checked legacy LTX candidates only; delete is unsupported");
        for key in &self.keys {
            println!("candidate: {}", serde_json::to_string(key.as_ref())?);
        }
        println!("plan SHA-256: {}", self.sha256);
        Ok(())
    }
}

impl Original {
    fn check_backup(&self, file: File) -> Result<()> {
        ensure!(
            self.size > 0 && file.metadata()?.len() == self.size,
            "raw backup length mismatch"
        );
        let mut hasher = Sha256::new();
        let len = io::copy(&mut file.take(self.size.saturating_add(1)), &mut hasher)?;
        ensure!(
            len == self.size && format!("{:x}", hasher.finalize()) == self.sha256,
            "raw backup checksum mismatch"
        );
        Ok(())
    }

    async fn check_source(
        &self,
        store: &dyn ObjectStore,
        key: &Key,
        source: &Inventory,
    ) -> Result<()> {
        let meta = &source[key];
        let strong_md5 = self
            .etag
            .strip_prefix('"')
            .and_then(|tag| tag.strip_suffix('"'))
            .is_some_and(|tag| {
                tag.len() == 32
                    && tag
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
        ensure!(
            strong_md5
                && meta.version.is_none()
                && meta.e_tag.as_ref() == Some(&self.etag)
                && meta.size == self.size
                && meta.last_modified.to_rfc3339() == self.last_modified,
            "legacy LTX source metadata drift or unsupported ETag/version"
        );
        let object = store
            .get_opts(
                key,
                GetOptions {
                    if_match: Some(self.etag.clone()),
                    ..Default::default()
                },
            )
            .await?;
        ensure!(
            object.meta == *meta,
            "legacy LTX source changed between list and GET"
        );
        let timestamp = Attribute::Metadata("litestream-timestamp".into());
        ensure!(
            object
                .attributes
                .get(&Attribute::ContentType)
                .map(AsRef::as_ref)
                == self.content_type.as_deref()
                && object.attributes.get(&timestamp).map(AsRef::as_ref)
                    == self.litestream_timestamp.as_deref()
                && object
                    .attributes
                    .iter()
                    .all(|(attr, value)| *attr == Attribute::ContentType
                        || *attr == timestamp
                        || (*attr == Attribute::StorageClass && value.as_ref() == "STANDARD")),
            "legacy LTX source metadata drift or unsupported attributes"
        );
        let mut stream = object.into_stream();
        let mut hasher = Sha256::new();
        let mut len = 0_u64;
        while let Some(chunk) = stream.try_next().await? {
            len = len
                .checked_add(chunk.len() as u64)
                .context("legacy LTX source length overflow")?;
            ensure!(len <= self.size, "legacy LTX source length drift");
            hasher.update(chunk);
        }
        ensure!(
            len == self.size && format!("{:x}", hasher.finalize()) == self.sha256,
            "legacy LTX source checksum drift"
        );
        Ok(())
    }
}
