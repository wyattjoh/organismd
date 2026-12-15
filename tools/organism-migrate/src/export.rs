use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use celld_ltx::object_store::path::Path as Key;
use celld_ltx::object_store::{GetOptions, ObjectMeta, ObjectStore};
use celld_ltx::{
    ObjectStoreConfig, ReplicaClient, TXID, client::epochs::EpochChain, ltx::FileInfo, replica,
};
use futures::TryStreamExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::database::{self, Fingerprint};
use crate::{kv, r2, registry, workflow};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub format: u32,
    pub bucket: String,
    pub app: String,
    pub registry_sha256: String,
    pub cells: Vec<Cell>,
    #[serde(default)]
    pub kv_blobs: Option<Vec<kv::Blob>>,
    #[serde(default)]
    pub r2_objects: Option<Vec<r2::Object>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cell {
    pub cell: String,
    pub file: String,
    #[serde(deserialize_with = "unique_rows")]
    pub rows: BTreeMap<String, u64>,
    pub sha256: String,
    pub sqlite_sha256: String,
}

fn unique_rows<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<String, u64>, D::Error> {
    struct Rows;
    impl<'de> serde::de::Visitor<'de> for Rows {
        type Value = BTreeMap<String, u64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique table row counts")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut rows = BTreeMap::new();
            while let Some((name, count)) = access.next_entry()? {
                if rows.insert(name, count).is_some() {
                    return Err(serde::de::Error::custom("duplicate table row count"));
                }
            }
            Ok(rows)
        }
    }
    d.deserialize_map(Rows)
}

impl Cell {
    pub fn matches(&self, fingerprint: &Fingerprint) -> bool {
        self.rows == fingerprint.rows
            && self.sha256 == fingerprint.sha256
            && self.sqlite_sha256 == fingerprint.sqlite_sha256
    }
}

#[derive(Deserialize)]
struct Node {
    node: String,
    expires_ms: u64,
    log: Option<NodeLog>,
}

#[derive(Deserialize)]
struct NodeLog {
    state: String,
    epoch: u64,
}

#[derive(Deserialize)]
struct Ownership {
    epoch: u64,
}

#[derive(Deserialize)]
struct Retired {
    retired_below: u64,
}

pub(crate) type Inventory = BTreeMap<Key, ObjectMeta>;
type Locations<'a> = BTreeMap<(i32, TXID, TXID), &'a ObjectMeta>;
type CellEpochs<'a> = BTreeMap<String, BTreeMap<u64, Locations<'a>>>;
type Replicas<'a> = BTreeMap<String, (u64, BTreeMap<u64, Locations<'a>>)>;

pub(crate) async fn run(
    endpoint: String,
    bucket: String,
    region: String,
    app: String,
    out: PathBuf,
) -> Result<()> {
    ensure!(
        out.symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        "Export directory must not exist and must be accessible"
    );
    let store = connect(endpoint, &bucket, region, &app)?;
    let registry_sha256 = registry::export_hash(store.as_ref(), &app).await?;
    let before = source(store.as_ref(), &app).await?;
    let epochs = epochs(store.as_ref(), &before, &app).await?;

    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = tempfile::Builder::new()
        .prefix(".organism-export-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .context("create private staging directory for Export")?;
    let mut manifest = Manifest {
        format: 2,
        bucket,
        app: app.clone(),
        registry_sha256,
        cells: Vec::new(),
        kv_blobs: None,
        r2_objects: Some(r2::inventory(store.as_ref(), &app, &before).await?),
    };
    let mut kv_blobs = Vec::new();
    let mut blobs = BTreeSet::new();
    for (cell, (owner_epoch, epochs)) in epochs {
        let file = format!("{:08}.sqlite", manifest.cells.len());
        let output = stage.path().join(&file);
        restore(store.as_ref(), epochs, &output).await?;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600))?;
        let (class, _) = cell
            .split_once(':')
            .context("invalid celld cell coordinates")?;
        let Fingerprint {
            rows,
            sha256,
            sqlite_sha256,
        } = database::inspect(&output)?;
        if class == kv::CLASS {
            for entry in kv::entries(&output, &app, &cell, owner_epoch)? {
                if let Some((key, sha256)) = entry.blob {
                    let bytes =
                        read_kv_blob(store.as_ref(), &before, &key, entry.size, &sha256).await?;
                    if blobs.insert(key.clone()) {
                        let file = format!("kv-{:08}.blob", kv_blobs.len());
                        let output = stage.path().join(&file);
                        let mut payload = OpenOptions::new()
                            .mode(0o600)
                            .write(true)
                            .create_new(true)
                            .open(output)?;
                        payload.write_all(&bytes)?;
                        payload.sync_all()?;
                        kv_blobs.push(kv::Blob {
                            key: key.to_string(),
                            file,
                            sha256,
                            size: entry.size,
                        });
                    }
                }
            }
        }
        if workflow::is_class(class) {
            workflow::inspect(&output, &cell)
                .await
                .with_context(|| format!("Workflow cell {cell}"))?;
        }
        manifest.cells.push(Cell {
            cell,
            file,
            rows,
            sha256,
            sqlite_sha256,
        });
    }
    check_source(store.as_ref(), &app, &before, true).await?;
    ensure!(
        manifest.registry_sha256 == registry::export_hash(store.as_ref(), &app).await?,
        "Registry record changed"
    );
    manifest.kv_blobs = Some(kv_blobs);
    publish(stage.path(), &out, manifest)?;
    Ok(())
}

pub(crate) fn connect(
    endpoint: String,
    bucket: &str,
    region: String,
    app: &str,
) -> Result<std::sync::Arc<dyn ObjectStore>> {
    ensure!(valid_app(app), "invalid App name");
    ensure!(
        !bucket.is_empty()
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'),
        "pass a bucket name, not a URL or Prefix"
    );
    let url = url::Url::parse(&endpoint).map_err(|_| anyhow::anyhow!("invalid S3 endpoint URL"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.host().is_some()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https"
                || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))),
        "S3 endpoint must use HTTPS (HTTP is allowed only on IPv4 loopback), without credentials or URL parameters"
    );
    let config = ObjectStoreConfig {
        bucket: bucket.to_owned(),
        path: String::new(),
        region,
        endpoint,
        access_key_id: credential("AWS_ACCESS_KEY_ID")?,
        secret_access_key: credential("AWS_SECRET_ACCESS_KEY")?,
        session_token: std::env::var("AWS_SESSION_TOKEN").unwrap_or_default(),
        force_path_style: true,
        skip_verify: false,
        part_size: 0,
        timestamp_metadata_key: Default::default(),
    };
    config
        .build_store()
        .map_err(|_| anyhow::anyhow!("cannot configure S3 client"))
}

pub(crate) async fn source(store: &dyn ObjectStore, app: &str) -> Result<Inventory> {
    let before = inventory(store, app).await?;
    check_nodes(store, &before, app).await?;
    Ok(before)
}

pub(crate) async fn check_source(
    store: &dyn ObjectStore,
    app: &str,
    before: &Inventory,
    include_destination: bool,
) -> Result<()> {
    let current = inventory(store, app).await?;
    // Exclude the objects this import writes from the legacy view, not
    // from destination verification. All other records must stay unchanged.
    let included = |k: &Key| include_destination || !legacy_excluded(k, app);
    ensure!(
        before
            .iter()
            .filter(|(k, _)| included(k))
            .eq(current.iter().filter(|(k, _)| included(k))),
        "App Prefix changed"
    );
    Ok(())
}

fn legacy_excluded(key: &Key, app: &str) -> bool {
    key.as_ref().strip_prefix(app).is_some_and(|suffix| {
        suffix.starts_with("/v1/do/")
            || suffix.starts_with(crate::import::ALARM_PREFIX)
            || suffix.starts_with("/v1/services/kv/blobs/")
            || suffix.starts_with("/buckets/")
    })
}

pub(crate) fn credential(name: &str) -> Result<String> {
    let value = std::env::var(name).with_context(|| format!("set {name} for the source bucket"))?;
    ensure!(!value.is_empty(), "{name} must not be empty");
    Ok(value)
}

fn valid_app(app: &str) -> bool {
    let alnum = |b: u8| b.is_ascii_digit() || b.is_ascii_lowercase();
    let bytes = app.as_bytes();
    bytes.len() <= 63
        && bytes.first().copied().is_some_and(alnum)
        && bytes.last().copied().is_some_and(alnum)
        && bytes.iter().copied().all(|b| alnum(b) || b == b'-')
}

async fn read(
    store: &dyn ObjectStore,
    key: &Key,
    expected: Option<&ObjectMeta>,
) -> Result<Vec<u8>> {
    let options = GetOptions {
        if_match: expected.and_then(|meta| meta.e_tag.clone()),
        version: expected.and_then(|meta| meta.version.clone()),
        ..Default::default()
    };
    let result = store
        .get_opts(key, options)
        .await
        .map_err(|_| anyhow::anyhow!("cannot read expected source object"))?;
    if let Some(expected) = expected {
        ensure!(
            result.meta == *expected,
            "source metadata changed during export"
        );
    }
    Ok(result
        .bytes()
        .await
        .map_err(|_| anyhow::anyhow!("cannot read source object body"))?
        .to_vec())
}

pub(crate) async fn read_kv_blob(
    store: &dyn ObjectStore,
    source: &Inventory,
    key: &Key,
    size: usize,
    sha256: &str,
) -> Result<Vec<u8>> {
    let meta = source
        .get(key)
        .context("referenced legacy KV blob is missing")?;
    ensure!(meta.size == size as u64, "legacy KV blob size mismatch");
    let bytes = read(store, key, Some(meta)).await?;
    ensure!(
        bytes.len() == size && format!("{:x}", Sha256::digest(&bytes)) == sha256,
        "legacy KV blob checksum mismatch"
    );
    Ok(bytes)
}

async fn inventory(store: &dyn ObjectStore, app: &str) -> Result<Inventory> {
    let prefix = Key::from(app);
    let mut listing = store.list(Some(&prefix));
    let mut keys = BTreeMap::new();
    while let Some(meta) = listing
        .try_next()
        .await
        .map_err(|_| anyhow::anyhow!("cannot list App Prefix"))?
    {
        ensure!(meta.e_tag.is_some(), "source object does not have an ETag");
        ensure!(
            keys.insert(meta.location.clone(), meta).is_none(),
            "duplicate source object in listing"
        );
    }
    Ok(keys)
}

async fn check_nodes(store: &dyn ObjectStore, inventory: &Inventory, app: &str) -> Result<()> {
    let mut nodes = BTreeMap::new();
    let prefix = format!("{app}/");
    let now: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?;
    for (key, meta) in inventory {
        let relative = key
            .as_ref()
            .strip_prefix(&prefix)
            .context("invalid source key")?;
        let Some(file) = relative.strip_prefix("nodes/") else {
            continue;
        };
        let node: Node = serde_json::from_slice(&read(store, key, Some(meta)).await?)
            .map_err(|_| anyhow::anyhow!("invalid celld Node lease"))?;
        ensure!(
            file.strip_suffix(".json")
                .is_some_and(|name| name == node.node && !name.contains('/') && !name.is_empty()),
            "unexpected celld Node lease key"
        );
        // celld's takeover gate: no folded log (a Node that never opened a
        // fleet ensemble, so every ack was bucket-proved) or a sealed one
        // means the bucket is complete; Open or Recovering needs celld
        // recovery first.
        ensure!(
            node.log
                .as_ref()
                .is_none_or(|log| log.state == "sealed" && log.epoch > 0),
            "open or recovering celld Node log; stop the celld fleet cleanly so it seals before export"
        );
        ensure!(
            node.expires_ms <= now,
            "celld Node lease is still live; stop the fleet before export"
        );
        nodes.insert(node.node, node.log.is_some());
    }
    ensure!(
        !nodes.is_empty(),
        "no stopped celld Node leases found for App"
    );
    for key in inventory.keys() {
        let relative = key
            .as_ref()
            .strip_prefix(&prefix)
            .context("invalid source key")?;
        if let Some(log) = relative.strip_prefix("log/") {
            ensure!(
                !log.ends_with(".loss.json"),
                "celld reported a node-log data-loss incident; export refused"
            );
            let Some((node, _)) = log.split_once('/') else {
                bail!("unexpected legacy celld Node log record")
            };
            let Some(logged) = nodes.get(node) else {
                bail!("celld Node log is missing its stopped Node lease record")
            };
            ensure!(
                *logged,
                "celld Node lease records no log but log objects exist; refusing an unexplained state"
            );
        }
    }
    Ok(())
}

pub(crate) async fn epochs<'a>(
    store: &dyn ObjectStore,
    inventory: &'a Inventory,
    app: &str,
) -> Result<Replicas<'a>> {
    let prefix = format!("{app}/cells/");
    let mut owners = BTreeMap::new();
    let mut retired = BTreeMap::new();
    let mut cells = CellEpochs::new();
    for (key, meta) in inventory {
        let Some(relative) = key.as_ref().strip_prefix(&prefix) else {
            continue;
        };
        let Some((cell, payload)) = relative.split_once('/') else {
            bail!("unexpected celld cell key")
        };
        ensure!(
            !payload.starts_with("facets/"),
            "facets are not supported (separate replica stream)"
        );
        ensure!(cell.contains(':'), "invalid celld cell coordinates");
        if payload == "own.json" {
            let owner: Ownership = serde_json::from_slice(&read(store, key, Some(meta)).await?)
                .map_err(|_| anyhow::anyhow!("invalid celld cell ownership record"))?;
            owners.insert(cell.to_owned(), owner.epoch);
            continue;
        }
        if payload == "ltx/retired.json" {
            let mark: Retired = serde_json::from_slice(&read(store, key, Some(meta)).await?)
                .map_err(|_| anyhow::anyhow!("invalid celld LTX retirement marker"))?;
            retired.insert(cell.to_owned(), mark.retired_below);
            continue;
        }
        let (epoch_number, level, min, max) = ltx_coordinates(payload)?;
        cells
            .entry(cell.to_owned())
            .or_default()
            .entry(epoch_number)
            .or_default()
            .insert((level, min, max), meta);
    }
    for (cell, below) in retired {
        let epochs = cells
            .get_mut(&cell)
            .context("celld LTX retirement marker has no replica")?;
        epochs.retain(|epoch, _| *epoch >= below);
    }
    ensure!(
        owners.len() == cells.len()
            && cells
                .iter()
                .all(|(cell, epochs)| owners.get(cell).is_some_and(|owner| epochs
                    .last_key_value()
                    .is_some_and(|(latest, _)| latest <= owner))),
        "celld cell ownership and LTX inventory do not agree"
    );
    Ok(cells
        .into_iter()
        .map(|(cell, epochs)| {
            let epoch = owners[&cell];
            (cell, (epoch, epochs))
        })
        .collect())
}

fn ltx_coordinates(payload: &str) -> Result<(u64, i32, TXID, TXID)> {
    let parts = payload.split('/').collect::<Vec<_>>();
    let ["ltx", epoch, level, name] = parts.as_slice() else {
        bail!("unexpected celld cell storage key")
    };
    let epoch = epoch
        .strip_prefix('e')
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0 && format!("e{n}") == *epoch)
        .context("invalid celld cell epoch")?;
    let level = i32::from_str_radix(level, 16)
        .ok()
        .filter(|n| (0..=replica::SNAPSHOT_LEVEL).contains(n) && format!("{n:04x}") == *level)
        .context("invalid celld LTX level")?;
    let (min, max) = celld_ltx::ltx::parse_filename(name)
        .ok()
        .filter(|(min, max)| {
            *min > TXID(0) && min <= max && celld_ltx::ltx::format_filename(*min, *max) == *name
        })
        .context("invalid celld LTX filename")?;
    Ok((epoch, level, min, max))
}

pub(crate) fn legacy_ltx_key(key: &Key, app: &str) -> bool {
    key.as_ref()
        .strip_prefix(app)
        .and_then(|suffix| suffix.strip_prefix("/cells/"))
        .and_then(|suffix| suffix.split_once('/'))
        .is_some_and(|(cell, payload)| cell.contains(':') && ltx_coordinates(payload).is_ok())
}

pub(crate) async fn restore<'a>(
    store: &'a dyn ObjectStore,
    epochs: BTreeMap<u64, Locations<'a>>,
    output: &Path,
) -> Result<()> {
    let clients = epochs
        .into_iter()
        .map(|(epoch, locations)| (epoch, ListedEpoch { store, locations }))
        .collect();
    let chain = EpochChain::build(clients)
        .await
        .map_err(|_| anyhow::anyhow!("cannot construct celld LTX epoch chain"))?;
    replica::restore(&chain, output, TXID(0))
        .await
        .map_err(|_| anyhow::anyhow!("cannot restore celld LTX epoch chain"))?;
    Ok(())
}

// Plan from the same inventory we recheck before publication, not an
// independent LIST that could silently miss the newest committed segment.
struct ListedEpoch<'a> {
    store: &'a dyn ObjectStore,
    locations: Locations<'a>,
}

use celld_ltx::error::{Error as LtxError, Result as LtxResult};

#[async_trait::async_trait]
impl ReplicaClient for ListedEpoch<'_> {
    async fn ltx_files(&self, level: i32, seek: TXID) -> LtxResult<Vec<FileInfo>> {
        self.locations
            .iter()
            .filter(|((listed, min, _), _)| *listed == level && *min >= seek)
            .map(|(&(level, min_txid, max_txid), meta)| {
                Ok(FileInfo {
                    level,
                    min_txid,
                    max_txid,
                    size: meta
                        .size
                        .try_into()
                        .map_err(|_| LtxError::Other("invalid LTX size".into()))?,
                    created_at: Some(meta.last_modified.into()),
                    ..Default::default()
                })
            })
            .collect()
    }

    async fn open_ltx_file(&self, level: i32, min: TXID, max: TXID) -> LtxResult<Vec<u8>> {
        let meta = self
            .locations
            .get(&(level, min, max))
            .ok_or(LtxError::TxNotAvailable)?;
        read(self.store, &meta.location, Some(meta))
            .await
            .map_err(|_| LtxError::Other("could not read the inventoried LTX version".into()))
    }

    async fn write_ltx_file(&self, _: i32, _: TXID, _: TXID, _: &[u8]) -> LtxResult<FileInfo> {
        Err(read_only())
    }

    async fn delete_ltx_files(&self, _: &[FileInfo]) -> LtxResult<()> {
        Err(read_only())
    }

    async fn delete_all(&self) -> LtxResult<()> {
        Err(read_only())
    }
}

fn read_only() -> LtxError {
    LtxError::Other("the export replica is read-only".into())
}

fn publish(stage: &Path, out: &Path, manifest: Manifest) -> Result<()> {
    // Reserve a fresh name without replacing even an empty existing directory.
    // The last rename is the completion marker; a partial publication has none.
    let staged_manifest = stage.join("manifest.json");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged_manifest)?;
    serde_json::to_writer_pretty(&mut file, &manifest)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    DirBuilder::new()
        .mode(0o700)
        .create(out)
        .context("reserve private Export directory")?;
    for cell in &manifest.cells {
        fs::rename(stage.join(&cell.file), out.join(&cell.file))
            .context("publish restored SQLite image")?;
    }
    for blob in manifest.kv_blobs.iter().flatten() {
        fs::rename(stage.join(&blob.file), out.join(&blob.file))
            .context("publish checksummed KV blob")?;
    }
    fs::rename(staged_manifest, out.join("manifest.json")).context("publish Export manifest")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use celld_ltx::object_store::PutPayload;
    use celld_ltx::object_store::memory::InMemory;

    use super::*;

    const APP: &str = "app";

    async fn put(store: &InMemory, key: &str, body: impl Into<PutPayload>) {
        store.put(&Key::from(key), body.into()).await.unwrap();
    }

    fn lease(node: &str, expires_ms: u64, log: Option<(&str, u64)>) -> String {
        let mut value = serde_json::json!({"node": node, "expires_ms": expires_ms});
        if let Some((state, epoch)) = log {
            value["log"] = serde_json::json!({"state": state, "epoch": epoch});
        }
        value.to_string()
    }

    async fn check(objects: &[(&str, String)]) -> Result<()> {
        let store = InMemory::new();
        for (key, body) in objects {
            put(&store, key, body.clone()).await;
        }
        let before = inventory(&store, APP).await?;
        check_nodes(&store, &before, APP).await
    }

    fn refusal(result: Result<()>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    #[tokio::test]
    async fn accepts_a_stopped_node_with_no_log() {
        check(&[("app/nodes/app.0.json", lease("app.0", 1, None))])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn accepts_a_stopped_node_with_a_sealed_log() {
        check(&[
            (
                "app/nodes/app.0.json",
                lease("app.0", 1, Some(("sealed", 1))),
            ),
            ("app/log/app.0/1.json", "{}".into()),
        ])
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn refuses_open_recovering_and_unepoched_logs() {
        for (state, epoch) in [("open", 1), ("recovering", 1), ("sealed", 0)] {
            let error = refusal(
                check(&[(
                    "app/nodes/app.0.json",
                    lease("app.0", 1, Some((state, epoch))),
                )])
                .await,
            );
            assert!(error.contains("open or recovering"), "{state}: {error}");
        }
    }

    #[tokio::test]
    async fn refuses_a_live_lease_with_or_without_a_log() {
        let live = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 60_000;
        for log in [None, Some(("sealed", 1))] {
            let error =
                refusal(check(&[("app/nodes/app.0.json", lease("app.0", live, log))]).await);
            assert!(error.contains("still live"), "{error}");
        }
    }

    #[tokio::test]
    async fn refuses_a_logless_node_that_has_log_objects() {
        let error = refusal(
            check(&[
                ("app/nodes/app.0.json", lease("app.0", 1, None)),
                ("app/log/app.0/1.json", "{}".into()),
            ])
            .await,
        );
        assert!(error.contains("records no log"), "{error}");
    }

    #[tokio::test]
    async fn refuses_a_data_loss_incident() {
        let error = refusal(
            check(&[
                ("app/nodes/app.0.json", lease("app.0", 1, None)),
                ("app/log/app.0.loss.json", "{}".into()),
            ])
            .await,
        );
        assert!(error.contains("data-loss"), "{error}");
    }

    #[tokio::test]
    async fn refuses_an_app_with_no_node_leases() {
        let error = refusal(check(&[("app/other", "x".into())]).await);
        assert!(error.contains("no stopped celld Node leases"), "{error}");
    }
}
