//! Immutable native binding sets. Only the Registry and the App's Commit
//! lock determine which set can be restored or reclaimed.

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use futures::TryStreamExt;
use object_store::{ObjectStore, PutMode, path::Path};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::{SECRETS, Sealer};
use crate::{bucket::Bucket, token};

/// Secret values keyed first by Worker script, then binding name. This never
/// forms part of a staged Artifact or a serializable Registry record.
pub type SecretBindings = BTreeMap<String, BTreeMap<String, SecretBinding>>;

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SecretBinding {
    SecretText {
        text: String,
    },
    Json {
        json: Value,
    },
    SecretKey {
        key_base64: Option<String>,
        key_jwk: Option<Map<String, Value>>,
        algorithm: Algorithm,
        #[serde(default)]
        extractable: bool,
        usages: Vec<KeyUsage>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum Algorithm {
    Name(String),
    Params(Map<String, Value>),
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyUsage {
    Encrypt,
    Decrypt,
    Sign,
    Verify,
    DeriveKey,
    DeriveBits,
    WrapKey,
    UnwrapKey,
}

/// An opaque, randomly generated key segment, not derived from secret values.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SetId(String);

impl<'de> Deserialize<'de> for SetId {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let id = String::deserialize(input)?;
        if !valid_id(&id) {
            return Err(serde::de::Error::custom("invalid Commit secret set id"));
        }
        Ok(Self(id))
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn prefix(app: &str, created: u64) -> String {
    format!("{SECRETS}/{app}/{created}/sets")
}

fn key(app: &str, created: u64, id: &SetId) -> String {
    format!("{}/{}.age", prefix(app, created), id.0)
}

#[derive(Serialize, Deserialize)]
struct Envelope<T> {
    at: String,
    bindings: T,
}

pub fn identity_required() -> String {
    format!(
        "a secrets identity is required: set secrets.identityFile or provide the systemd credential {}",
        super::IDENTITY_CREDENTIAL
    )
}

pub async fn stage(
    bucket: &Bucket,
    sealer: &Sealer,
    app: &str,
    created: u64,
    bindings: &SecretBindings,
) -> anyhow::Result<SetId> {
    let id = SetId(token::hex(&token::random::<16>()?));
    let at = key(app, created, &id);
    let bytes = serde_json::to_vec(&Envelope {
        at: at.clone(),
        bindings,
    })
    .map_err(|_| anyhow::anyhow!("encode Commit secret set"))?;
    bucket
        .put_conditional(&Path::from(at), sealer.seal(&bytes)?, PutMode::Create)
        .await?;
    Ok(id)
}

pub async fn load(
    bucket: &Bucket,
    sealer: &Sealer,
    app: &str,
    created: u64,
    id: &SetId,
) -> anyhow::Result<SecretBindings> {
    let at = key(app, created, id);
    let bytes = bucket
        .get(&at)
        .await?
        .context("recorded Commit secret set is missing")?;
    let plaintext = sealer.open(&bytes)?;
    let envelope: Envelope<SecretBindings> = serde_json::from_slice(&plaintext)
        .map_err(|_| anyhow::anyhow!("invalid sealed Commit secret set"))?;
    if envelope.at != at {
        bail!("sealed Commit secret set belongs to a different object");
    }
    Ok(envelope.bindings)
}

pub async fn discard(bucket: &Bucket, app: &str, created: u64, id: &SetId) -> anyhow::Result<()> {
    bucket.delete(&key(app, created, id)).await
}

pub async fn inventory(bucket: &Bucket) -> anyhow::Result<BTreeMap<(String, u64), Vec<SetId>>> {
    let mut sets = BTreeMap::<_, Vec<_>>::new();
    let root = Path::from(SECRETS);
    let mut objects = bucket.store().list(Some(&root));
    while let Some(object) = objects.try_next().await? {
        let mut parts = object.location.prefix_match(&root).into_iter().flatten();
        let (Some(app), Some(created), Some(directory), Some(file), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let app = app.as_ref();
        if directory.as_ref() != "sets" || crate::app::validate_name(app).is_err() {
            continue;
        }
        let Ok(created) = created.as_ref().parse::<u64>() else {
            continue;
        };
        let Some(id) = file.as_ref().strip_suffix(".age").filter(|id| valid_id(id)) else {
            continue;
        };
        sets.entry((app.to_owned(), created))
            .or_default()
            .push(SetId(id.to_owned()));
    }
    Ok(sets)
}

/// Only call with the authoritative Registry record, after retirement of the
/// earlier Instance, or after restore has fenced an uncertain Registry write.
pub async fn prune(
    bucket: &Bucket,
    app: &str,
    created: u64,
    keep: Option<&SetId>,
) -> anyhow::Result<()> {
    let keep = keep.map(|id| key(app, created, id));
    let prefix = Path::from(prefix(app, created));
    let mut objects = bucket.store().list(Some(&prefix));
    while let Some(object) = objects.try_next().await? {
        if Some(object.location.as_ref()) != keep.as_deref() {
            bucket.delete(object.location.as_ref()).await?;
        }
    }
    Ok(())
}
