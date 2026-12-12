//! Offline Registry handoff. The immutable object contains the legacy bytes,
//! not a re-encoding of the fields needed for the idle workerd stub.
use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use object_store::path::Path;
use object_store::{ObjectStore, PutMode, PutOptions, UpdateVersion};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use crate::{bucket, lease};

const MAX_RECORD: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Legacy {
    app: LegacyApp,
    runtime: Option<String>,
    managed_by: Option<ManagedBy>,
    previous_owner: Option<String>,
    #[serde(default)]
    class_keys: BTreeMap<String, String>,
    #[serde(default)]
    created: u64,
    generation: u64,
    port: u16,
    #[serde(default)]
    deleting: bool,
    #[serde(default)]
    deleted: bool,
    committing: Option<String>,
    #[serde(default)]
    access_commit_pending: bool,
    #[serde(default)]
    rolling_back: bool,
    version: Option<String>,
    artifact: Option<String>,
    deployed: Option<LegacyDeployed>,
    #[serde(rename = "migrationError")]
    _migration_error: Option<String>,
    #[serde(default, rename = "nonce")]
    nonce: String,
}

// Validate the celld-era Registry wire shape without turning the old
// deployment into workerd inputs. See the legacy Record and WorkerEntry.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyDeployed {
    #[serde(rename = "workers")]
    _workers: Vec<LegacyWorker>,
    #[serde(default, rename = "vars")]
    _vars: BTreeMap<String, String>,
    #[serde(rename = "secrets")]
    _secrets: Option<LegacySecrets>,
    #[serde(rename = "defaultScript")]
    _default_script: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
#[allow(
    dead_code,
    reason = "validate the legacy wire variants, never replay them"
)]
enum LegacyWorker {
    Artifact(String),
    Named(LegacyNamedWorker),
    Router(LegacyRouter),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyNamedWorker {
    #[serde(rename = "artifact")]
    _artifact: String,
    #[serde(rename = "script")]
    _script: String,
    #[serde(rename = "service")]
    _service: Option<LegacyService>,
    #[serde(rename = "public")]
    _public: Option<LegacyWorkerPublic>,
    #[serde(rename = "access")]
    _access: Option<LegacyWorkerAccess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyRouter {
    #[serde(rename = "artifact")]
    _artifact: String,
    #[serde(rename = "router")]
    _router: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyService {
    #[serde(rename = "tags")]
    _tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyWorkerPublic {
    #[serde(rename = "hostnames")]
    _hostnames: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyWorkerAccess {
    #[serde(rename = "version")]
    _version: u32,
    #[serde(rename = "digest")]
    _digest: String,
    #[serde(rename = "policyCount")]
    _policy_count: usize,
    #[serde(rename = "requiresCaps")]
    _requires_caps: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacySecrets {
    #[serde(rename = "urlVar")]
    _url_var: String,
    #[serde(rename = "tokenVar")]
    _token_var: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyApp {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    placement_weight: Option<u64>,
    // Retain these in the byte backup only. The Stack re-establishes
    // workerd environment and per-Worker exposure at its first Commit.
    #[serde(default, skip_serializing)]
    env: BTreeMap<String, String>,
    #[serde(rename = "tailscale", skip_serializing)]
    _tailscale: Option<LegacyTailscale>,
    #[serde(default, rename = "workerServices", skip_serializing)]
    _worker_services: Vec<String>,
    #[serde(rename = "public", skip_serializing)]
    _public: Option<LegacyAppPublic>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyTailscale {
    #[serde(rename = "tags")]
    _tags: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyAppPublic {
    #[serde(rename = "hostname")]
    _hostname: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ManagedBy {
    stack: String,
    stage: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Stub {
    app: LegacyApp,
    runtime: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_by: Option<ManagedBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_owner: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    class_keys: BTreeMap<String, String>,
    created: u64,
    generation: u64,
    port: u16,
    nonce: String,
}

fn legacy(bytes: &[u8], app: &str) -> Result<Legacy> {
    let record: Legacy = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid legacy Registry record"))?;
    let settings = &record.app;
    ensure!(
        settings.name == app
            && settings
                .owner
                .as_ref()
                .is_none_or(|owner| !owner.is_empty() && owner.len() <= 512)
            && settings.memory_mb != Some(0)
            && settings.placement_weight != Some(0)
            && settings.env.iter().all(|(key, value)| {
                !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0')
            })
            && record.created < u64::MAX
            && !record.deleted
            && !record.deleting
            && record.committing.is_none()
            && !record.access_commit_pending
            && !record.rolling_back
            && matches!(record.runtime.as_deref(), None | Some("celld")),
        "Registry record is not an active, settled legacy App with valid settings"
    );
    Ok(record)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn active_key(app: &str) -> Path {
    Path::from(format!("_organism/apps/{app}.json"))
}

#[derive(PartialEq)]
struct Stored {
    bytes: Vec<u8>,
    version: UpdateVersion,
}

async fn read(store: &dyn ObjectStore, key: &Path) -> Result<Option<Stored>> {
    let Some(object) = bucket::get(store, key)
        .await
        .with_context(|| format!("read {key}"))?
    else {
        return Ok(None);
    };
    ensure!(
        object.meta.size <= MAX_RECORD
            && object
                .meta
                .e_tag
                .as_ref()
                .is_some_and(|tag| !tag.is_empty()),
        "Registry object {key} is oversized or has no ETag"
    );
    let version = UpdateVersion {
        e_tag: object.meta.e_tag.clone(),
        version: object.meta.version.clone(),
    };
    let bytes = object
        .bytes()
        .await
        .with_context(|| format!("read {key} body"))?;
    Ok(Some(Stored {
        bytes: bytes.to_vec(),
        version,
    }))
}

async fn active(store: &dyn ObjectStore, key: &Path) -> Result<Stored> {
    read(store, key)
        .await?
        .context("live Registry record is missing")
}

pub async fn export_hash(store: &dyn ObjectStore, app: &str) -> Result<String> {
    let record = active(store, &active_key(app)).await?;
    legacy(&record.bytes, app)?;
    Ok(digest(&record.bytes))
}

pub struct Plan {
    key: Path,
    backup_key: Path,
    active: Stored,
    backup: Option<Stored>,
    stub: Vec<u8>,
    rollback_nonce_prefix: Option<String>,
}

impl Plan {
    pub async fn load(
        store: &dyn ObjectStore,
        app: &str,
        legacy_hash: &str,
        manifest_hash: &str,
        rollback: bool,
    ) -> Result<Self> {
        let key = active_key(app);
        let backup_key = Path::from(format!("_organism/celld-backup/apps/{app}.json"));
        let active = active(store, &key).await?;
        let backup = read(store, &backup_key).await?;
        if rollback {
            let backup = backup
                .as_ref()
                .context("legacy Registry backup is missing")?;
            ensure!(
                active.version.version.is_none() && backup.version.version.is_none(),
                "rollback requires unversioned Registry objects with conditional PUT"
            );
        }
        let bytes = if let Some(backup) = &backup {
            ensure!(
                digest(&backup.bytes) == legacy_hash,
                "legacy Registry backup checksum mismatch"
            );
            &backup.bytes
        } else {
            ensure!(
                digest(&active.bytes) == legacy_hash,
                "legacy Registry checksum mismatch (or missing backup)"
            );
            &active.bytes
        };
        let legacy = legacy(bytes, app)?;
        if rollback {
            ensure!(
                legacy.version.is_none() && legacy.artifact.is_none() && legacy.deployed.is_none(),
                "rollback does not authenticate legacy deployments; refusing a legacy Version, Artifact or Deployment"
            );
        }
        let stub = serde_json::to_vec_pretty(&Stub {
            app: legacy.app,
            runtime: "workerd",
            managed_by: legacy.managed_by,
            previous_owner: legacy.previous_owner,
            class_keys: legacy.class_keys,
            created: legacy.created,
            generation: legacy.generation,
            port: legacy.port,
            // One reproducible byte string for lost-response settlement. This
            // is not a Version and will be replaced by the daemon's next CAS.
            nonce: format!("celld-migrate-v1:{manifest_hash}"),
        })?;
        let rollback_nonce_prefix = rollback.then(|| format!("celld-rollback-v1:{manifest_hash}:"));
        if let Some(prefix) = &rollback_nonce_prefix {
            ensure!(
                active.bytes == stub || restored(&active.bytes, bytes, app, prefix)?,
                "rollback requires the exact idle workerd Registry stub or its completed restore; live Registry record conflicts"
            );
        } else {
            ensure!(
                active.bytes == *bytes || (backup.is_some() && active.bytes == stub),
                "live Registry record conflicts with the checked legacy record and intended workerd stub"
            );
        }
        Ok(Self {
            key,
            backup_key,
            active,
            backup,
            stub,
            rollback_nonce_prefix,
        })
    }

    pub fn published(&self) -> bool {
        self.active.bytes == self.stub
    }

    pub async fn check(&self, store: &dyn ObjectStore) -> Result<()> {
        ensure!(
            active(store, &self.key).await? == self.active,
            "live Registry record changed"
        );
        let backup = read(store, &self.backup_key).await?;
        ensure!(backup == self.backup, "legacy Registry backup changed");
        Ok(())
    }

    pub fn prune_anchors(&self) -> Result<(String, &str, &str)> {
        let backup = self
            .backup
            .as_ref()
            .context("legacy Registry backup is missing")?;
        ensure!(
            self.published(),
            "prune requires the exact idle workerd Registry stub"
        );
        ensure!(
            self.active.version.version.is_none() && backup.version.version.is_none(),
            "prune preview requires unversioned Registry objects"
        );
        Ok((
            digest(&self.active.bytes),
            self.active
                .version
                .e_tag
                .as_deref()
                .context("idle Registry stub has no ETag")?,
            backup
                .version
                .e_tag
                .as_deref()
                .context("legacy Registry backup has no ETag")?,
        ))
    }

    pub fn report_rollback_preview(&self) {
        if self.published() {
            println!(
                "dry run: would restore {} from {} with a fresh nonce; no data or backup objects would change",
                self.key, self.backup_key
            );
        } else {
            println!("dry run: {} already restored; no changes", self.key);
        }
    }

    pub async fn rollback(&self, store: &dyn ObjectStore, lease: &lease::Lease) -> Result<()> {
        let prefix = self
            .rollback_nonce_prefix
            .as_ref()
            .context("missing rollback plan")?;
        let backup = self.backup.as_ref().context("missing rollback backup")?;
        self.check(store).await?;
        if !self.published() {
            println!("{} already restored; no Registry changes", self.key);
            return Ok(());
        }
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| anyhow::anyhow!("generate a Registry restore nonce"))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let body = with_nonce(&backup.bytes, &format!("{prefix}{suffix}"))?;
        // An exact copy would revive the legacy ETag and could admit an old
        // conditional write. A retry never CASes from a newly read predecessor.
        lease.check()?;
        put(
            store,
            &self.key,
            &body,
            PutMode::Update(self.active.version.clone()),
        )
        .await;
        let written = active(store, &self.key).await?;
        ensure!(
            written.bytes == body,
            "legacy Registry restore CAS was not confirmed"
        );
        ensure!(
            read(store, &self.backup_key).await?.as_ref() == Some(backup),
            "legacy Registry backup changed"
        );
        lease.check()?;
        println!(
            "restored legacy Registry {} SHA-256 {} {:?}; backup and both data layouts retained",
            self.key,
            digest(&written.bytes),
            written.version
        );
        Ok(())
    }

    pub async fn publish(&self, store: &dyn ObjectStore, lease: &lease::Lease) -> Result<()> {
        self.check(store).await?;
        if self.published() {
            self.report_existing();
            return Ok(());
        }
        if self.backup.is_none() {
            lease.check()?;
            put(store, &self.backup_key, &self.active.bytes, PutMode::Create).await;
        }
        let backup = read(store, &self.backup_key)
            .await?
            .context("legacy Registry backup create was not confirmed")?;
        ensure!(
            backup.bytes == self.active.bytes,
            "legacy Registry backup checksum mismatch"
        );
        // Never CAS against an ETag discovered by rereading a newer App.
        // The one we planned and verified is the only allowed predecessor.
        ensure!(
            active(store, &self.key).await? == self.active,
            "live Registry record changed"
        );
        lease.check()?;
        put(
            store,
            &self.key,
            &self.stub,
            PutMode::Update(self.active.version.clone()),
        )
        .await;
        let written = active(store, &self.key).await?;
        ensure!(
            written.bytes == self.stub,
            "workerd Registry stub CAS was not confirmed"
        );
        ensure!(
            read(store, &self.backup_key).await?.as_ref() == Some(&backup),
            "legacy Registry backup changed"
        );
        lease.check()?;
        self.report(&written, &backup);
        Ok(())
    }

    pub fn report_existing(&self) {
        if let Some(backup) = &self.backup {
            self.report(&self.active, backup);
        }
    }

    fn report(&self, stub: &Stored, backup: &Stored) {
        println!(
            "verified idle workerd Registry stub {} SHA-256 {} {:?}; legacy backup {} SHA-256 {} {:?}",
            self.key,
            digest(&stub.bytes),
            stub.version,
            self.backup_key,
            digest(&backup.bytes),
            backup.version
        );
    }
}

fn with_nonce(bytes: &[u8], nonce: &str) -> Result<Vec<u8>> {
    // Keep values (including nested deployment metadata) as JSON fragments;
    // only the top-level envelope and the nonce are serialized anew.
    let mut record: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(bytes)?;
    record.insert(
        "nonce".into(),
        RawValue::from_string(serde_json::to_string(nonce)?)?,
    );
    Ok(serde_json::to_vec(&record)?)
}

fn restored(active: &[u8], backup: &[u8], app: &str, prefix: &str) -> Result<bool> {
    let Ok(record) = legacy(active, app) else {
        return Ok(false);
    };
    let valid_nonce = record.nonce.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    Ok(valid_nonce && active == with_nonce(backup, &record.nonce)?)
}

async fn put(store: &dyn ObjectStore, key: &Path, bytes: &[u8], mode: PutMode) {
    // An error (including a lost response followed by a failed retry) does
    // not prove the write failed; the caller must confirm exact bytes.
    let _ = store
        .put_opts(
            key,
            bytes.to_vec().into(),
            PutOptions {
                mode,
                ..Default::default()
            },
        )
        .await;
}
