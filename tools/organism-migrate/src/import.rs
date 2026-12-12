use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Args;
use futures::TryStreamExt as _;
use hmac::{Hmac, Mac as _};
use object_store::path::Path as Key;
use object_store::{ObjectMeta, ObjectStore, PutMode, PutOptions};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::bucket::{self, Bucket};
use crate::export::{self, Manifest};
use crate::{database, lease, snapshot};

const MAX_MANIFEST: u64 = 16 * 1024 * 1024;
const MAX_DB: u64 = 256 * 1024 * 1024;

#[derive(Args)]
pub struct Input {
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    bucket: String,
    #[arg(long, default_value = "us-east-1")]
    region: String,
    #[arg(long)]
    app: String,
    /// Private Export directory, with trusted ancestors.
    #[arg(long)]
    from: PathBuf,
    /// SHA-256 of the exact approved manifest.json, not of a re-serialization.
    #[arg(long)]
    manifest_sha256: String,
    /// A legacy hosting Worker name. Repeat for a co-hosted Worker.
    #[arg(long, required = true)]
    script: Vec<String>,
}

struct Object {
    prefix: Key,
    gzip: PathBuf,
    size: u64,
    checksum: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Owner {
    node: String,
    epoch: u64,
    from: u64,
}

impl Owner {
    fn imported() -> Self {
        Self {
            node: String::new(),
            epoch: snapshot::EPOCH.into(),
            from: snapshot::EPOCH.into(),
        }
    }
}

pub async fn run(input: Input, lease_ttl: Option<u64>) -> Result<()> {
    let store = export::connect(input.endpoint, &input.bucket, input.region, &input.app)?;
    // POSIX treats a trailing `/` or `/.` as a directory walk, which can
    // make O_NOFOLLOW check the wrong component. Normalize that spelling
    // before opening, then address every member relative to this descriptor.
    let from: PathBuf = input.from.components().collect();
    let dir = File::from(
        open(
            &from,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open private Export directory without following a symlink")?,
    );
    private(&dir.metadata()?, 0o700)?;
    let mut manifest_file = export_file(&dir, "manifest.json")?;
    let mut bytes = Vec::new();
    (&mut manifest_file)
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "manifest exceeds size limit"
    );
    ensure!(
        digest(&bytes) == input.manifest_sha256,
        "manifest checksum mismatch"
    );
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid Export manifest"))?;
    ensure!(
        manifest.format == 1 && manifest.bucket == input.bucket && manifest.app == input.app,
        "manifest format, Bucket or App mismatch"
    );
    let scripts: BTreeSet<_> = input.script.iter().map(String::as_str).collect();
    ensure!(
        scripts.len() == input.script.len()
            && scripts
                .iter()
                .all(|s| !s.is_empty() && !s.contains('/') && !s.contains(':')),
        "invalid or duplicate legacy Worker name"
    );
    let parent = from
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = tempfile::Builder::new()
        .prefix(".organism-import-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let (registry, source) = export::source(store.as_ref(), &input.app).await?;
    ensure!(
        registry == manifest.registry_sha256,
        "legacy Registry checksum mismatch"
    );
    let mut epochs = export::epochs(store.as_ref(), &source, &input.app).await?;
    ensure!(
        epochs.len() == manifest.cells.len(),
        "manifest does not cover the legacy cells"
    );
    let mut objects = BTreeMap::new();
    for (index, cell) in manifest.cells.iter().enumerate() {
        ensure!(
            cell.file == format!("{index:08}.sqlite"),
            "unexpected or duplicate SQLite filename in manifest"
        );
        let chain = epochs
            .remove(&cell.cell)
            .context("unknown or duplicate manifest cell")?;
        let (namespace, id, actor) = coordinates(&cell.cell, &scripts)?;
        let mut file = export_file(&dir, &cell.file)?;
        let db = stage.path().join("convert.sqlite");
        let copied = io::copy(&mut (&mut file).take(MAX_DB + 1), &mut File::create(&db)?)?;
        ensure!(
            copied <= MAX_DB && copied == file.metadata()?.len(),
            "SQLite image exceeds the size limit or changed"
        );
        ensure!(
            cell.matches(&database::inspect(&db, false)?),
            "SQLite image or logical checksum mismatch"
        );
        // Version 1 didn't record an inventory digest. Re-restore under the
        // inventoried ETags instead of trusting that sealed logs are unchanged.
        let restored = stage.path().join("source.sqlite");
        export::restore(store.as_ref(), chain, &restored).await?;
        ensure!(
            cell.matches(&database::inspect(&restored, false)?),
            "current legacy replica differs from the Export"
        );
        fs::remove_file(restored)?;
        let name = database::convert(&db, &cell.cell)?;
        if let Some(name) = name {
            let key = Sha256::digest(namespace.as_bytes());
            ensure!(
                mac(&key, name.as_bytes())[..16] == actor[..16],
                "legacy actor name does not match its ID"
            );
        }
        let prefix = Key::from(format!(
            "{}/v1/do/{}/{}",
            input.app,
            namespace_hash(&namespace),
            id
        ));
        let gzip = stage.path().join(format!("{index:08}.gz"));
        let (size, checksum) = snapshot::write(&db, &gzip)?;
        fs::remove_file(db)?;
        ensure!(
            objects
                .insert(
                    prefix.clone(),
                    Object {
                        prefix,
                        gzip,
                        size,
                        checksum
                    }
                )
                .is_none(),
            "duplicate destination actor"
        );
    }
    export::check_source(store.as_ref(), &input.app, &registry, &source, false).await?;

    match lease_ttl {
        None => {
            verify_all(store.as_ref(), &input.app, &objects).await?;
            export::check_source(store.as_ref(), &input.app, &registry, &source, false).await?;
        }
        Some(ttl) => {
            let lease = lease::Lease::acquire(
                Bucket(store.clone()),
                &input.bucket,
                Duration::from_secs(ttl),
            )
            .await?;
            let renewal = lease.spawn_renewal();
            let result = lease::guard(&lease.fence(), async {
                export::check_source(store.as_ref(), &input.app, &registry, &source, false).await?;
                install(store.as_ref(), &input.app, &objects, &lease).await?;
                export::check_source(store.as_ref(), &input.app, &registry, &source, false).await?;
                lease.check()
            })
            .await;
            renewal.abort();
            // An unsuccessful or ambiguous PUT may still reach storage. Don't
            // hand the Bucket back early after failure: let the lease expire.
            if result.is_ok() {
                let _ = renewal.await;
                tokio::time::timeout(Duration::from_secs(5), lease.release())
                    .await
                    .context("timed out releasing the Bucket lease")?;
            }
            result?;
        }
    }
    println!("verified {} object snapshot(s)", objects.len());
    Ok(())
}

fn private(meta: &Metadata, mode: u32) -> Result<()> {
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o7777 == mode,
        "Export directory must be owned by this user (0700), with private files (0600)"
    );
    Ok(())
}

fn export_file(dir: &File, name: &str) -> Result<File> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("open private Export file without following a symlink")?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "Export file is not a singly linked regular file"
    );
    private(&meta, 0o600)?;
    Ok(file)
}

fn coordinates<'a>(cell: &'a str, scripts: &BTreeSet<&str>) -> Result<(String, &'a str, [u8; 32])> {
    let (class, id) = cell
        .split_once(':')
        .context("invalid celld cell coordinates")?;
    ensure!(
        !class.is_empty() && !class.starts_with("__") && !class.contains('/'),
        "bundled or unsupported celld class; conversion is not implemented"
    );
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid celld actor ID"
    );
    let mut actor = [0; 32];
    for (index, byte) in actor.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16)?;
    }
    // A class name alone doesn't identify its hosting Worker in celld's
    // bucket layout. The ID authenticates the candidate namespace key.
    let candidates = scripts
        .iter()
        .map(|s| format!("cells:v1:{}:{s}:{class}", s.len()));
    let mut matches = candidates
        .filter(|ns| mac(&Sha256::digest(ns.as_bytes()), &actor[..16])[..16] == actor[16..]);
    let namespace = matches
        .next()
        .context("no legacy Worker namespace matches the actor ID")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous legacy Worker namespace"
    );
    Ok((namespace, id, actor))
}

fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut signer = Hmac::<Sha256>::new_from_slice(key).expect("SHA-256 accepts this key length");
    signer.update(data);
    signer.finalize().into_bytes().into()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn namespace_hash(namespace: &str) -> String {
    let mut hash = Sha256::new();
    for part in ["workerd cluster namespace v1", "", namespace] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(&hash.finalize()[..16])
}

async fn destination(
    store: &dyn ObjectStore,
    app: &str,
    objects: &BTreeMap<Key, Object>,
) -> Result<BTreeMap<Key, ObjectMeta>> {
    let allowed = objects
        .values()
        .flat_map(|o| [o.key(snapshot::KEY), o.key("own.json")])
        .collect::<BTreeSet<_>>();
    // The cluster adds `v1/` beneath the configured App Prefix. A prior
    // Node lease, alarm, or other cluster record isn't part of this import.
    let prefix = Key::from(format!("{app}/v1"));
    let mut listed = store.list(Some(&prefix));
    let mut inventory = BTreeMap::new();
    while let Some(meta) = listed.try_next().await? {
        ensure!(
            allowed.contains(&meta.location) && meta.e_tag.is_some(),
            "unexpected or unversioned workerd destination object"
        );
        ensure!(
            inventory.insert(meta.location.clone(), meta).is_none(),
            "duplicate workerd destination object"
        );
    }
    Ok(inventory)
}

async fn install(
    store: &dyn ObjectStore,
    app: &str,
    objects: &BTreeMap<Key, Object>,
    lease: &lease::Lease,
) -> Result<()> {
    destination(store, app, objects).await?;
    // Check every existing destination before writing the first one.
    for object in objects.values() {
        object.state(store).await?;
    }
    for object in objects.values() {
        let (has_snapshot, has_owner) = object.state(store).await?;
        if has_owner {
            continue;
        }
        if !has_snapshot {
            let payload = fs::read(&object.gzip)?;
            lease.check()?;
            create(store, &object.key(snapshot::KEY), payload).await;
            // Settle a conflict or uncertain response strictly by readback.
            ensure!(
                object.check_snapshot(store, None).await?,
                "snapshot create was not confirmed"
            );
        }
        lease.check()?;
        create(
            store,
            &object.key("own.json"),
            serde_json::to_vec(&Owner::imported())?,
        )
        .await;
        ensure!(
            object.check_owner(store, None).await?,
            "owner create was not confirmed"
        );
    }
    verify_all(store, app, objects).await
}

async fn verify_all(
    store: &dyn ObjectStore,
    app: &str,
    objects: &BTreeMap<Key, Object>,
) -> Result<()> {
    let before = destination(store, app, objects).await?;
    ensure!(
        before.len() == 2 * objects.len(),
        "destination snapshot or ownership record is missing"
    );
    for object in objects.values() {
        ensure!(
            object
                .check_owner(store, before.get(&object.key("own.json")))
                .await?
                && object
                    .check_snapshot(store, before.get(&object.key(snapshot::KEY)))
                    .await?,
            "destination snapshot or ownership record is missing"
        );
    }
    ensure!(
        before == destination(store, app, objects).await?,
        "workerd destination changed during verification"
    );
    Ok(())
}

async fn create(store: &dyn ObjectStore, key: &Key, body: Vec<u8>) {
    // The caller always confirms by reading; a failed response doesn't prove
    // the create failed, and a successful response doesn't prove parity.
    let _ = store
        .put_opts(
            key,
            body.into(),
            PutOptions {
                mode: PutMode::Create,
                ..PutOptions::default()
            },
        )
        .await;
}

fn version_matches(observed: &ObjectMeta, expected: Option<&ObjectMeta>) -> Result<()> {
    ensure!(
        expected.is_none_or(|meta| meta.e_tag == observed.e_tag && meta.size == observed.size),
        "workerd destination changed during verification"
    );
    Ok(())
}

impl Object {
    fn key(&self, suffix: &str) -> Key {
        Key::from(format!("{}/{suffix}", self.prefix))
    }

    async fn state(&self, store: &dyn ObjectStore) -> Result<(bool, bool)> {
        let owner = self.check_owner(store, None).await?;
        let snapshot = self.check_snapshot(store, None).await?;
        ensure!(
            !owner || snapshot,
            "destination ownership exists without its snapshot"
        );
        Ok((snapshot, owner))
    }

    async fn check_owner(
        &self,
        store: &dyn ObjectStore,
        expected: Option<&ObjectMeta>,
    ) -> Result<bool> {
        let Some(object) = bucket::get(store, &self.key("own.json")).await? else {
            return Ok(false);
        };
        version_matches(&object.meta, expected)?;
        ensure!(object.meta.size <= 4096, "invalid workerd ownership length");
        let owner = serde_json::from_slice::<Owner>(&object.bytes().await?)
            .map_err(|_| anyhow::anyhow!("invalid workerd ownership record"))?;
        ensure!(owner == Owner::imported(), "destination ownership mismatch");
        Ok(true)
    }

    async fn check_snapshot(
        &self,
        store: &dyn ObjectStore,
        expected: Option<&ObjectMeta>,
    ) -> Result<bool> {
        let Some(object) = bucket::get(store, &self.key(snapshot::KEY)).await? else {
            return Ok(false);
        };
        version_matches(&object.meta, expected)?;
        ensure!(
            object.meta.size <= self.size + self.size / 100 + 1024 * 1024,
            "workerd snapshot exceeds expected size"
        );
        snapshot::verify(&object.bytes().await?, self.size, &self.checksum)
            .map_err(|_| anyhow::anyhow!("destination snapshot checksum or format mismatch"))?;
        Ok(true)
    }
}
