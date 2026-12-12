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
use crate::{database, kv, lease, prune, queue, r2, registry, snapshot, workflow};

pub(crate) const ALARM_PREFIX: &str = "/v1/alarms/organism-migrate/";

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
    /// Authorize R2 CopyObject only on a single SeaweedFS 4.53 S3 gateway.
    #[arg(long)]
    r2_seaweedfs_single_gateway: bool,
}

struct Object {
    prefix: Key,
    gzip: PathBuf,
    size: u64,
    checksum: String,
    blobs: BTreeMap<Key, Payload>,
    alarm: Option<Alarm>,
}

struct Alarm {
    key: Key,
    body: Vec<u8>,
}

impl Alarm {
    fn new(app: &str, namespace: &str, id: &str, at_ms: i64, name: Option<&str>) -> Self {
        // workerd cluster/log.rs ascending(): lowercase hex with a length prefix.
        let hex = format!("{at_ms:x}");
        let at = char::from(b'a' + hex.len() as u8 - 1);
        // No nodes/ record: stock workerd discovers this synthetic node via its
        // orphan scan. A real Node's ID is random hex, so it cannot collide.
        // The time, namespace and actor already distinguish every imported alarm.
        Self {
            key: Key::from(format!("{app}{ALARM_PREFIX}{at}{hex}/{namespace}/{id}/a1")),
            body: name.unwrap_or_default().as_bytes().to_vec(),
        }
    }

    async fn check(&self, store: &dyn ObjectStore, expected: Option<&ObjectMeta>) -> Result<bool> {
        let Some(object) = bucket::get(store, &self.key).await? else {
            return Ok(false);
        };
        version_matches(&object.meta, expected)?;
        ensure!(
            object.meta.size == self.body.len() as u64 && object.bytes().await? == self.body,
            "destination alarm index mismatch"
        );
        Ok(true)
    }
}

struct Payload {
    path: PathBuf,
    size: u64,
    sha256: String,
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

pub enum Operation {
    Import(u64),
    Verify,
    Prune(prune::Input),
    Rollback(Option<u64>),
}

pub async fn run(input: Input, operation: Operation) -> Result<()> {
    let store = export::connect(
        input.endpoint.clone(),
        &input.bucket,
        input.region.clone(),
        &input.app,
    )?;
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
        matches!(
            (manifest.format, &manifest.kv_blobs, &manifest.r2_objects),
            (1, None, None) | (2, Some(_), Some(_))
        ) && manifest.bucket == input.bucket
            && manifest.app == input.app,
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
    let registry = registry::Plan::load(
        store.as_ref(),
        &input.app,
        &manifest.registry_sha256,
        &input.manifest_sha256,
        matches!(operation, Operation::Rollback(_)),
    )
    .await?;
    let source = export::source(store.as_ref(), &input.app).await?;
    if matches!(operation, Operation::Rollback(_)) {
        let receipts = Key::from(format!("{}/r2-multipart", input.app));
        let deploy = Key::from(format!("{}/deploy", input.app));
        ensure!(
            !source.keys().any(|key| key.prefix_matches(&deploy)),
            "legacy deploy objects are present; rollback does not authenticate legacy deployments"
        );
        ensure!(
            !source.keys().any(|key| key.prefix_matches(&receipts)),
            "workerd R2 multipart state is present; rollback refused"
        );
    }
    let prune = if let Operation::Prune(args) = &operation {
        let anchors = registry.prune_anchors()?;
        let receipts = Key::from(format!("{}/r2-multipart", input.app));
        ensure!(
            !source.keys().any(|key| key.prefix_matches(&receipts)),
            "workerd R2 multipart state is present; prune refused"
        );
        let scope = prune::Scope {
            endpoint: &input.endpoint,
            bucket: &input.bucket,
            region: &input.region,
            app: &input.app,
            manifest_sha256: &input.manifest_sha256,
        };
        Some(
            prune::Plan::load(
                args,
                scope,
                anchors,
                &scripts,
                &dir,
                store.as_ref(),
                &source,
            )
            .await?,
        )
    } else {
        None
    };
    let r2_prefix = r2::source_prefix(&input.app);
    let source_r2 = manifest.r2_objects.as_deref().unwrap_or_default();
    let has_r2 = !source_r2.is_empty()
        || source
            .keys()
            .any(|key| key.as_ref().starts_with(&r2_prefix));
    let copier = if has_r2 && matches!(operation, Operation::Import(_)) && !registry.published() {
        ensure!(
            input.r2_seaweedfs_single_gateway,
            "R2 publication requires --r2-seaweedfs-single-gateway and a verified SeaweedFS 4.53 single gateway"
        );
        Some(r2::Copier::seaweed_single_gateway(
            &input.endpoint,
            &input.bucket,
            &input.region,
        )?)
    } else {
        None
    };
    let r2 = r2::prepare(store.as_ref(), &input.app, &source, source_r2).await?;
    let mut epochs = export::epochs(store.as_ref(), &source, &input.app).await?;
    ensure!(
        epochs.len() == manifest.cells.len(),
        "manifest does not cover the legacy cells"
    );
    let mut objects = BTreeMap::new();
    let mut manifest_blobs = BTreeMap::new();
    for (index, blob) in manifest.kv_blobs.iter().flatten().enumerate() {
        ensure!(
            blob.file == format!("kv-{index:08}.blob")
                && manifest_blobs
                    .insert(Key::parse(&blob.key)?, blob)
                    .is_none(),
            "unexpected or duplicate KV blob in manifest"
        );
    }
    let mut used_blobs = BTreeSet::new();
    let mut workflow_workers = BTreeMap::new();
    for (index, cell) in manifest.cells.iter().enumerate() {
        ensure!(
            cell.file == format!("{index:08}.sqlite"),
            "unexpected or duplicate SQLite filename in manifest"
        );
        let (owner_epoch, chain) = epochs
            .remove(&cell.cell)
            .context("unknown or duplicate manifest cell")?;
        let kind = match cell.cell.split_once(':').map(|(class, _)| class) {
            Some(kv::CLASS) => database::Kind::Kv,
            Some("__D1Database") => database::Kind::D1,
            Some(queue::CLASS) => database::Kind::Queue,
            Some(class) if workflow::is_class(class) => database::Kind::Workflow,
            _ => database::Kind::Object,
        };
        let bundled_kv = kind == database::Kind::Kv;
        ensure!(
            kind == database::Kind::Object || manifest.format == 2,
            "bundled cell requires a new Export"
        );
        let coordinates = coordinates(&cell.cell, &scripts)?;
        let mut file = export_file(&dir, &cell.file)?;
        let mut db = stage.path().join("convert.sqlite");
        let copied = io::copy(&mut (&mut file).take(MAX_DB + 1), &mut File::create(&db)?)?;
        ensure!(
            copied <= MAX_DB && copied == file.metadata()?.len(),
            "SQLite image exceeds the size limit or changed"
        );
        ensure!(
            cell.matches(&database::inspect(&db)?),
            "SQLite image or logical checksum mismatch"
        );
        // Version 1 didn't record an inventory digest. Re-restore under the
        // inventoried ETags instead of trusting that sealed logs are unchanged.
        let restored = stage.path().join("source.sqlite");
        export::restore(store.as_ref(), chain, &restored).await?;
        ensure!(
            cell.matches(&database::inspect(&restored)?),
            "current legacy replica differs from the Export"
        );
        fs::remove_file(restored)?;
        let Some((mut namespace, id, actor)) = coordinates else {
            database::validate_cron(&db, &cell.cell).context("unexpected celld Cron metadata")?;
            // Keep the checked legacy Cron cell, but never seed its pending
            // tick. The redeployed Stack supplies workerd's schedules.
            fs::remove_file(db)?;
            continue;
        };
        let mut id = id.to_owned();
        let terminal_workflow = if kind == database::Kind::Workflow {
            workflow::inspect(&db, &cell.cell)
                .await
                .with_context(|| format!("Workflow cell {}", cell.cell))?
        } else {
            None
        };
        let database::Converted { name, mut alarm_ms } = database::convert(&db, &cell.cell, kind)?;
        let mut alarm_name = name.clone();
        if let Some(name) = &name {
            let key = Sha256::digest(namespace.as_bytes());
            ensure!(
                mac(&key, name.as_bytes())[..16] == actor[..16],
                "legacy actor name does not match its ID"
            );
        }
        if kind == database::Kind::D1 {
            let identity = name
                .as_deref()
                .filter(|name| !name.is_empty())
                .context("missing legacy D1 database identity")?;
            namespace = "organism:d1".to_owned();
            id = named_id(&namespace, identity);
        }
        let mut blobs = BTreeMap::new();
        if bundled_kv {
            let name = name.as_deref().context("missing legacy KV actor name")?;
            let kv_namespace = name
                .strip_suffix("/0")
                .filter(|ns| !ns.is_empty() && !ns.contains('/'))
                .context("unsupported celld KV shard or namespace")?;
            namespace = kv::TARGET_NAMESPACE.to_owned();
            id = named_id(&namespace, kv_namespace);
            let mut entries = Vec::new();
            for (n, mut entry) in kv::entries(&db, &input.app, &cell.cell, owner_epoch)?
                .into_iter()
                .enumerate()
            {
                let mut path = None;
                if entry.size > kv::INLINE {
                    let bytes = if let Some((key, digest)) = &entry.blob {
                        let record = manifest_blobs
                            .get(key)
                            .context("manifest omits a referenced KV blob")?;
                        ensure!(
                            record.size == entry.size && &record.sha256 == digest,
                            "KV blob manifest does not match the restored row"
                        );
                        let mut bytes = Vec::new();
                        export_file(&dir, &record.file)?
                            .take(record.size as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        ensure!(
                            bytes.len() == record.size && self::digest(&bytes) == *digest,
                            "KV blob checksum mismatch"
                        );
                        export::read_kv_blob(store.as_ref(), &source, key, entry.size, digest)
                            .await?;
                        used_blobs.insert(key.clone());
                        bytes
                    } else {
                        entry.inline.take().context("missing inline KV value")?
                    };
                    let sha256 = digest(&bytes);
                    // A distinct stable blob per row: deleting one row must
                    // not let workerd collect another row's identical value.
                    let blob_name =
                        digest(format!("organism-kv-import-v1:{sha256}:{}", entry.name).as_bytes());
                    let relative = format!("{id}/b/{blob_name}");
                    let key = Key::from(format!("{}/v1/services/kv/blobs/{relative}", input.app));
                    let file = stage.path().join(format!("{index:08}-kv-{n:08}"));
                    fs::write(&file, &bytes)?;
                    ensure!(
                        blobs
                            .insert(
                                key,
                                Payload {
                                    path: file,
                                    size: bytes.len() as u64,
                                    sha256
                                }
                            )
                            .is_none(),
                        "duplicate workerd KV blob path"
                    );
                    path = Some(relative);
                }
                entries.push((entry, path));
            }
            fs::remove_file(db)?;
            db = stage.path().join("kv.sqlite");
            kv::target(&db, entries)?;
        } else if kind == database::Kind::Queue {
            let name = name.as_deref().context("missing legacy Queue actor name")?;
            let target = stage.path().join("queue.sqlite");
            alarm_ms = queue::target(&target, &db, name)?;
            fs::remove_file(db)?;
            db = target;
            namespace = queue::TARGET_NAMESPACE.to_owned();
            let shard = format!("{name}#0");
            id = named_id(&namespace, &shard);
            alarm_name = Some(shard);
        } else if kind == database::Kind::Workflow {
            let Some(terminal) = terminal_workflow else {
                // celld leaves an empty cell after deletion or expiry, with
                // no Workflow instance to publish at the sealed boundary.
                fs::remove_file(db)?;
                continue;
            };
            let worker = workflow_workers
                .entry(terminal.workflow.clone())
                .or_insert_with(|| namespace.clone());
            ensure!(
                *worker == namespace,
                "duplicate legacy Workflow name across Workers"
            );
            namespace = format!("miniflare-workflows-{}", terminal.workflow);
            id = named_id(&namespace, &terminal.id);
            workflow::target(&db, terminal)?;
        }
        let namespace = namespace_hash(&namespace);
        let prefix = Key::from(format!("{}/v1/do/{namespace}/{id}", input.app));
        let alarm = alarm_ms
            .map(|at_ms| Alarm::new(&input.app, &namespace, &id, at_ms, alarm_name.as_deref()));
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
                        checksum,
                        blobs,
                        alarm,
                    }
                )
                .is_none(),
            "duplicate destination actor"
        );
    }
    ensure!(
        used_blobs.len() == manifest_blobs.len(),
        "manifest has unreferenced KV blobs"
    );
    export::check_source(store.as_ref(), &input.app, &source, false).await?;
    registry.check(store.as_ref()).await?;

    let lease_ttl = match operation {
        Operation::Verify | Operation::Prune(_) => None,
        Operation::Import(ttl) => Some(ttl),
        Operation::Rollback(ttl) => ttl,
    };
    match lease_ttl {
        None => {
            verify_all(store.as_ref(), &input.app, &objects).await?;
            r2::verify(store.as_ref(), &input.app, &r2).await?;
            ensure!(
                source_r2 == r2::inventory(store.as_ref(), &input.app, &source).await?,
                "legacy R2 inventory checksum changed"
            );
            let rollback = matches!(operation, Operation::Rollback(_));
            export::check_source(
                store.as_ref(),
                &input.app,
                &source,
                rollback || prune.is_some(),
            )
            .await?;
            registry.check(store.as_ref()).await?;
            if let (Operation::Prune(args), Some(plan)) = (&operation, prune) {
                plan.report(args)?;
            } else if rollback {
                registry.report_rollback_preview();
            } else {
                ensure!(
                    registry.published(),
                    "verified data but workerd Registry stub is not published"
                );
                registry.report_existing();
            }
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
                let rollback = matches!(operation, Operation::Rollback(_));
                export::check_source(store.as_ref(), &input.app, &source, rollback).await?;
                registry.check(store.as_ref()).await?;
                if rollback || registry.published() {
                    // A published stub is a completed cut. Do not repair data
                    // that may have changed during a subsequent activation.
                    verify_all(store.as_ref(), &input.app, &objects).await?;
                    r2::verify(store.as_ref(), &input.app, &r2).await?;
                } else {
                    install(
                        store.as_ref(),
                        &input.app,
                        &objects,
                        &r2,
                        copier.as_ref(),
                        &lease,
                    )
                    .await?;
                }
                ensure!(
                    source_r2 == r2::inventory(store.as_ref(), &input.app, &source).await?,
                    "legacy R2 inventory checksum changed"
                );
                export::check_source(store.as_ref(), &input.app, &source, rollback).await?;
                if rollback {
                    registry.rollback(store.as_ref(), &lease).await?;
                    export::check_source(store.as_ref(), &input.app, &source, true).await?;
                } else {
                    registry.publish(store.as_ref(), &lease).await?;
                }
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
    println!(
        "verified {} object snapshot(s) and {} R2 object(s)",
        objects.len(),
        r2.len()
    );
    Ok(())
}

fn private(meta: &Metadata, mode: u32) -> Result<()> {
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o7777 == mode,
        "Export directory must be owned by this user (0700), with private files (0600)"
    );
    Ok(())
}

pub(crate) fn export_file(dir: &File, name: &str) -> Result<File> {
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

fn coordinates<'a>(
    cell: &'a str,
    scripts: &BTreeSet<&str>,
) -> Result<Option<(String, &'a str, [u8; 32])>> {
    let (class, id) = cell
        .split_once(':')
        .context("invalid celld cell coordinates")?;
    if class == ".cron" {
        // In pinned celld, the reserved Cron ID is the deployment's script
        // name, not a hashed actor ID. Match its deploy-time name grammar.
        let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        ensure!(
            id.len() <= 63
                && id.bytes().next().is_some_and(alnum)
                && id.bytes().last().is_some_and(alnum)
                && id.bytes().all(|b| alnum(b) || b == b'-')
                && scripts.contains(id),
            "invalid or unknown legacy Cron Worker name"
        );
        return Ok(None);
    }
    ensure!(
        matches!(class, kv::CLASS | "__D1Database" | queue::CLASS)
            || workflow::is_class(class)
            || (!class.is_empty() && !class.starts_with("__") && !class.contains('/')),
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
    let candidates = match class {
        kv::CLASS => vec![kv::SOURCE_NAMESPACE.to_owned()],
        "__D1Database" => vec!["cells:v1:d1:__D1Database".to_owned()],
        queue::CLASS => vec![queue::SOURCE_NAMESPACE.to_owned()],
        class if let Some(script) = workflow::hosting_script(class) => {
            ensure!(
                !script.is_empty()
                    && script
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid legacy Workflow Worker name"
            );
            vec![format!("cells:v1:{}:{script}:{class}", script.len())]
        }
        _ => scripts
            .iter()
            .map(|s| format!("cells:v1:{}:{s}:{class}", s.len()))
            .collect(),
    }
    .into_iter();
    let mut matches = candidates
        .filter(|ns| mac(&Sha256::digest(ns.as_bytes()), &actor[..16])[..16] == actor[16..]);
    let namespace = matches
        .next()
        .context("no legacy Worker namespace matches the actor ID")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous legacy Worker namespace"
    );
    Ok(Some((namespace, id, actor)))
}

fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut signer = Hmac::<Sha256>::new_from_slice(key).expect("SHA-256 accepts this key length");
    signer.update(data);
    signer.finalize().into_bytes().into()
}

fn named_id(namespace: &str, name: &str) -> String {
    let key = Sha256::digest(namespace.as_bytes());
    let first = mac(&key, name.as_bytes());
    let second = mac(&key, &first[..16]);
    first[..16]
        .iter()
        .chain(&second[..16])
        .map(|b| format!("{b:02x}"))
        .collect()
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
        .flat_map(|o| {
            [o.key(snapshot::KEY), o.key("own.json")]
                .into_iter()
                .chain(o.blobs.keys().cloned())
                .chain(o.alarm.iter().map(|alarm| alarm.key.clone()))
        })
        .collect::<BTreeSet<_>>();
    // Live Node leases, alarms outside the import plan, and other cluster
    // records aren't part of this offline destination.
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
    r2: &[r2::CopyPlan],
    copier: Option<&r2::Copier>,
    lease: &lease::Lease,
) -> Result<()> {
    destination(store, app, objects).await?;
    r2::destination_inventory(store, app, r2).await?;
    // Check every existing destination before writing the first one.
    for object in objects.values() {
        object.state(store).await?;
    }
    for plan in r2 {
        plan.check(store, None).await?;
    }
    for plan in r2 {
        copier
            .context("no authorized R2 copy backend")?
            .install(store, plan, lease)
            .await?;
    }
    for object in objects.values() {
        let (has_snapshot, has_owner, has_alarm) = object.state(store).await?;
        if !has_owner {
            for (key, blob) in &object.blobs {
                if !blob.check(store, key, None).await? {
                    let bytes = fs::read(&blob.path)?;
                    lease.check()?;
                    create(store, key, bytes).await;
                    ensure!(
                        blob.check(store, key, None).await?,
                        "KV BLOBS create was not confirmed"
                    );
                }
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
        if let Some(alarm) = &object.alarm
            && !has_alarm
        {
            // A retry can fill in a missing index entry only after confirming
            // the matching snapshot and imported owner. Never arm a rival's DO.
            ensure!(
                object.check_owner(store, None).await?,
                "destination ownership disappeared"
            );
            lease.check()?;
            create(store, &alarm.key, alarm.body.clone()).await;
            ensure!(
                alarm.check(store, None).await?,
                "alarm index create was not confirmed"
            );
        }
    }
    verify_all(store, app, objects).await?;
    r2::verify(store, app, r2).await
}

async fn verify_all(
    store: &dyn ObjectStore,
    app: &str,
    objects: &BTreeMap<Key, Object>,
) -> Result<()> {
    let before = destination(store, app, objects).await?;
    ensure!(
        before.len()
            == objects
                .values()
                .map(|object| 2 + object.blobs.len() + usize::from(object.alarm.is_some()))
                .sum::<usize>(),
        "destination snapshot, ownership record, or alarm index entry is missing"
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
        if let Some(alarm) = &object.alarm {
            ensure!(
                alarm.check(store, before.get(&alarm.key)).await?,
                "destination alarm index entry is missing"
            );
        }
    }
    for (key, blob) in objects.values().flat_map(|object| &object.blobs) {
        ensure!(
            blob.check(store, key, before.get(key)).await?,
            "destination KV blob is missing"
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

impl Payload {
    async fn check(
        &self,
        store: &dyn ObjectStore,
        key: &Key,
        expected: Option<&ObjectMeta>,
    ) -> Result<bool> {
        let Some(body) = bucket::get(store, key).await? else {
            return Ok(false);
        };
        version_matches(&body.meta, expected)?;
        ensure!(
            body.meta.size == self.size && digest(&body.bytes().await?) == self.sha256,
            "destination KV blob checksum mismatch"
        );
        Ok(true)
    }
}

impl Object {
    fn key(&self, suffix: &str) -> Key {
        Key::from(format!("{}/{suffix}", self.prefix))
    }

    async fn state(&self, store: &dyn ObjectStore) -> Result<(bool, bool, bool)> {
        let owner = self.check_owner(store, None).await?;
        for (key, blob) in &self.blobs {
            ensure!(
                blob.check(store, key, None).await? || !owner,
                "owned KV snapshot has a missing blob"
            );
        }
        let snapshot = self.check_snapshot(store, None).await?;
        ensure!(
            !owner || snapshot,
            "destination ownership exists without its snapshot"
        );
        let alarm = if let Some(alarm) = &self.alarm {
            alarm.check(store, None).await?
        } else {
            false
        };
        // An alarm is the last publication step. Unlike a missing alarm,
        // an index with no owner cannot be a partial import we can resume.
        ensure!(
            !alarm || owner,
            "destination alarm exists without its imported owner"
        );
        Ok((snapshot, owner, alarm))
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
