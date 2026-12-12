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

#[derive(Serialize)]
struct Manifest<'a> {
    format: u32,
    bucket: &'a str,
    app: &'a str,
    registry_sha256: String,
    cells: Vec<Cell>,
}

#[derive(Serialize)]
struct Cell {
    cell: String,
    file: String,
    #[serde(flatten)]
    fingerprint: Fingerprint,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registry {
    app: App,
    runtime: Option<String>,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    deleting: bool,
    access_commit_pending: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct App {
    name: String,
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

type Inventory = BTreeMap<Key, ObjectMeta>;
type Locations<'a> = BTreeMap<(i32, TXID, TXID), &'a ObjectMeta>;
type CellEpochs<'a> = BTreeMap<String, BTreeMap<u64, Locations<'a>>>;

pub(crate) async fn run(
    endpoint: String,
    bucket: String,
    region: String,
    app: String,
    out: PathBuf,
) -> Result<()> {
    ensure!(valid_app(&app), "invalid App name");
    ensure!(
        !bucket.is_empty()
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'),
        "pass a bucket name, not a URL or Prefix"
    );
    ensure!(
        out.symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        "Export directory must not exist and must be accessible"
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
        bucket: bucket.clone(),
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
    let store = config
        .build_store()
        .map_err(|_| anyhow::anyhow!("cannot configure S3 client"))?;
    let registry_key = Key::from(format!("_organism/apps/{app}.json"));
    let (record, registry_sha256) = registry(store.as_ref(), &registry_key).await?;
    ensure!(
        record.app.name == app
            && !record.deleted
            && !record.deleting
            && record.access_commit_pending.is_none()
            && matches!(record.runtime.as_deref(), None | Some("celld")),
        "Registry record is not an active legacy App without an interrupted Commit"
    );
    let before = inventory(store.as_ref(), &app).await?;
    check_nodes(store.as_ref(), &before, &app).await?;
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
        format: 1,
        bucket: &bucket,
        app: &app,
        registry_sha256,
        cells: Vec::new(),
    };
    for (cell, epochs) in epochs {
        let file = format!("{:08}.sqlite", manifest.cells.len());
        let output = stage.path().join(&file);
        restore(store.as_ref(), epochs, &output).await?;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600))?;
        let (class, _) = cell
            .split_once(':')
            .context("invalid celld cell coordinates")?;
        let fingerprint = database::inspect(&output, class == "__KvNamespace")?;
        // The pinned celld version stores Workflow status in the structured-clone
        // __wf.meta value. Don't treat an undecoded ledger as terminal.
        ensure!(
            !(class == "__Workflow" || class.starts_with("__Workflow."))
                || fingerprint.rows["_cf_KV"] == 0,
            "cannot prove Workflow ledger is terminal; export refused"
        );
        manifest.cells.push(Cell {
            cell,
            file,
            fingerprint,
        });
    }
    ensure!(
        before == inventory(store.as_ref(), &app).await?,
        "App Prefix changed during export"
    );
    ensure!(
        manifest.registry_sha256 == registry(store.as_ref(), &registry_key).await?.1,
        "Registry record changed during export"
    );
    publish(stage.path(), &out, manifest)?;
    Ok(())
}

fn credential(name: &str) -> Result<String> {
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

async fn registry(store: &dyn ObjectStore, key: &Key) -> Result<(Registry, String)> {
    let bytes = read(store, key, None)
        .await
        .context("read legacy Registry record")?;
    let record = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid legacy Registry record"))?;
    Ok((record, format!("{:x}", Sha256::digest(bytes))))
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
    let mut nodes = BTreeSet::new();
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
        ensure!(
            node.log
                .is_some_and(|log| log.state == "sealed" && log.epoch > 0),
            "unsealed or missing celld Node log; stop the celld fleet and seal it before export"
        );
        ensure!(
            node.expires_ms <= now,
            "celld Node lease is still live; stop the fleet before export"
        );
        nodes.insert(node.node);
    }
    ensure!(!nodes.is_empty(), "no sealed celld Node logs found for App");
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
            ensure!(
                nodes.contains(node),
                "celld Node log is missing its sealed Node lease record"
            );
        }
        ensure!(
            !relative.starts_with("r2/"),
            "R2 manifest capture is not implemented; export refused rather than omitting data"
        );
        ensure!(
            !relative.starts_with("kv/blobs/") && !relative.starts_with("kv/blobs-v2/"),
            "blob-backed KV capture is not implemented; export refused rather than omitting data"
        );
    }
    Ok(())
}

async fn epochs<'a>(
    store: &dyn ObjectStore,
    inventory: &'a Inventory,
    app: &str,
) -> Result<CellEpochs<'a>> {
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
        let parts = payload.split('/').collect::<Vec<_>>();
        let ["ltx", epoch, level, name] = parts.as_slice() else {
            bail!("unexpected celld cell storage key")
        };
        let epoch_number = epoch
            .strip_prefix('e')
            .and_then(|str| str.parse::<u64>().ok())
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
    Ok(cells)
}

async fn restore<'a>(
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

fn publish(stage: &Path, out: &Path, manifest: Manifest<'_>) -> Result<()> {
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
    fs::rename(staged_manifest, out.join("manifest.json")).context("publish Export manifest")?;
    Ok(())
}
