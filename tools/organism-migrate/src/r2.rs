//! Pinned celld R2 objects and ADR 0024 publication. Multipart receipts are
//! private proxy state, not objects in either logical bucket layout.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use futures::TryStreamExt as _;
use md5::Md5;
use object_store::aws::{AwsAuthorizer, AwsCredential};
use object_store::client::HttpRequestBody;
use object_store::{Attribute, GetOptions, GetResult, ObjectMeta, ObjectStore, path::Path as Key};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::{
    bucket,
    export::{self, Inventory},
    lease,
};

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Object {
    source_key: String,
    destination_key: String,
    size: u64,
    sha256: String,
    metadata_sha256: String,
}

struct Source {
    record: Object,
    meta: ObjectMeta,
    attributes: Attributes,
    body_md5: String,
}

#[derive(Default, PartialEq, Eq, Serialize)]
struct Attributes {
    headers: BTreeMap<String, String>,
    user: BTreeMap<String, String>,
}

pub struct CopyPlan {
    source: Source,
    destination: Key,
    attributes: Attributes,
    /// Multipart sources (ETag `<md5>-<n>`) are re-uploaded as one PUT, so the
    /// destination ETag is the plain body MD5 (the proxy serves S3's ETag).
    multipart: bool,
}

/// S3 multipart ETag shape: 32 lowercase hex digits, '-', a part count.
fn multipart_etag(etag: &str) -> bool {
    let Some((md5, parts)) = etag.split_once('-') else {
        return false;
    };
    md5.len() == 32
        && md5.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !parts.starts_with('0')
        && parts.len() <= 5
        && !parts.is_empty()
        && parts.bytes().all(|b| b.is_ascii_digit())
}

pub struct Copier {
    endpoint: Url,
    client: reqwest::Client,
    credentials: AwsCredential,
    bucket: String,
    region: String,
}

#[cfg(test)]
mod tests {
    use super::multipart_etag;

    #[test]
    fn recognizes_only_multipart_etag_shapes() {
        let md5 = "0123456789abcdef0123456789abcdef";
        assert!(multipart_etag(&format!("{md5}-2")));
        assert!(multipart_etag(&format!("{md5}-10000")));
        for bad in [
            md5.to_owned(),
            format!("{md5}-0"),
            format!("{md5}-"),
            format!("{md5}-02"),
            format!("{md5}-2x"),
            format!("{md5}-123456"),
            format!("{}-2", md5.to_uppercase()),
            format!("{}-2", &md5[1..]),
        ] {
            assert!(!multipart_etag(&bad), "{bad}");
        }
    }
}

pub fn source_prefix(app: &str) -> String {
    format!("{app}/r2/")
}

pub async fn inventory(
    store: &dyn ObjectStore,
    app: &str,
    source: &Inventory,
) -> Result<Vec<Object>> {
    Ok(scan(store, app, source)
        .await?
        .into_iter()
        .map(|object| object.record)
        .collect())
}

pub async fn prepare(
    store: &dyn ObjectStore,
    app: &str,
    source: &Inventory,
    expected: &[Object],
) -> Result<Vec<CopyPlan>> {
    let sources = scan(store, app, source).await?;
    ensure!(
        sources.iter().map(|source| &source.record).eq(expected),
        "legacy R2 inventory checksum mismatch"
    );
    sources.into_iter().map(CopyPlan::new).collect()
}

async fn scan(store: &dyn ObjectStore, app: &str, source: &Inventory) -> Result<Vec<Source>> {
    let prefix = source_prefix(app);
    let mut keys = BTreeSet::new();
    let mut records = Vec::new();
    for (location, expected) in source {
        let Some(encoded) = location.as_ref().strip_prefix(&prefix) else {
            continue;
        };
        let target = destination(app, encoded, location)?;
        ensure!(
            keys.insert(target.clone()),
            "duplicate decoded R2 destination"
        );
        let object = store
            .get_opts(
                location,
                GetOptions {
                    if_match: expected.e_tag.clone(),
                    version: expected.version.clone(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| anyhow::anyhow!("cannot read inventoried legacy R2 object"))?;
        let meta = object.meta.clone();
        ensure!(
            same_version(&meta, expected),
            "legacy R2 object changed during inventory"
        );
        // Hash the original celld-r2 envelope, even if it represents a kind
        // we do not know how to publish yet. Never flatten custom keys.
        let attributes = attributes(&object)?;
        let metadata = serde_json::to_vec(&(
            &meta.e_tag,
            &meta.version,
            meta.last_modified.timestamp_millis(),
            &attributes,
        ))?;
        let metadata_sha256 = format!("{:x}", Sha256::digest(metadata));
        let (sha256, body_md5) = hash(object, expected.size).await?;
        records.push(Source {
            record: Object {
                source_key: location.to_string(),
                destination_key: target,
                size: expected.size,
                sha256,
                metadata_sha256,
            },
            meta,
            attributes,
            body_md5,
        });
    }
    Ok(records)
}

fn same_version(meta: &ObjectMeta, listed: &ObjectMeta) -> bool {
    meta.location == listed.location
        && meta.e_tag == listed.e_tag
        && meta.size == listed.size
        && meta.last_modified == listed.last_modified
        && listed
            .version
            .as_ref()
            .is_none_or(|version| meta.version.as_ref() == Some(version))
}

fn attributes(object: &GetResult) -> Result<Attributes> {
    let mut out = Attributes::default();
    for (field, value) in &object.attributes {
        let header = match field {
            Attribute::ContentDisposition => "content-disposition",
            Attribute::ContentEncoding => "content-encoding",
            Attribute::ContentLanguage => "content-language",
            Attribute::ContentType => "content-type",
            Attribute::CacheControl => "cache-control",
            Attribute::StorageClass => "storage-class",
            Attribute::Metadata(key) => {
                out.user.insert(key.to_string(), value.as_ref().to_owned());
                continue;
            }
            _ => anyhow::bail!("unsupported S3 attribute in R2 inventory"),
        };
        out.headers
            .insert(header.to_owned(), value.as_ref().to_owned());
    }
    Ok(out)
}

async fn hash(object: GetResult, expected_size: u64) -> Result<(String, String)> {
    let mut stream = object.into_stream();
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut size = 0u64;
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(|_| anyhow::anyhow!("cannot hash R2 object"))?
    {
        size = size
            .checked_add(chunk.len() as u64)
            .context("R2 object size overflow")?;
        ensure!(
            size <= expected_size,
            "R2 object exceeded its inventoried size"
        );
        sha.update(&chunk);
        md5.update(&chunk);
    }
    ensure!(size == expected_size, "R2 object had a short read");
    Ok((
        format!("{:x}", sha.finalize()),
        format!("{:x}", md5.finalize()),
    ))
}

fn destination(app: &str, encoded: &str, location: &Key) -> Result<String> {
    let (bucket, key) = encoded
        .split_once('/')
        .context("invalid legacy R2 object path")?;
    let mut bucket_chars = bucket.bytes();
    ensure!(
        bucket.len() <= 64
            && bucket_chars
                .next()
                .is_some_and(|b| b == b'_' || b.is_ascii_alphanumeric())
            && bucket_chars.all(|b| matches!(b, b'-' | b'_') || b.is_ascii_alphanumeric()),
        "invalid legacy R2 bucket name"
    );
    // celld escapes each path segment once, using a lone '%' for an empty
    // segment. The ADR 0024 target does not fold aliased object spellings.
    let key = key
        .split('/')
        .map(|part| {
            let decoded = if part == "%" {
                std::borrow::Cow::Borrowed("")
            } else {
                percent_decode_str(part)
                    .decode_utf8()
                    .map_err(|_| anyhow::anyhow!("unsafe decoded R2 key"))?
            };
            ensure!(
                !decoded.is_empty()
                    && decoded != "."
                    && decoded != ".."
                    && !decoded.contains(['/', '\\'])
                    && !decoded
                        .chars()
                        .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}')),
                "unsafe decoded R2 key"
            );
            Ok(decoded)
        })
        .collect::<Result<Vec<_>>>()?
        .join("/");
    ensure!(
        key.len() <= 1024 && Key::from(format!("{app}/r2/{bucket}/{key}")) == *location,
        "unsafe decoded R2 key or noncanonical legacy encoding"
    );
    let target = format!("{app}/buckets/{bucket}/{key}");
    ensure!(
        target.len() <= 1024,
        "decoded R2 destination exceeds S3 key limit"
    );
    Ok(target)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct LegacyEnvelope {
    custom: BTreeMap<String, String>,
    http: LegacyHttp,
    checksums: BTreeMap<String, String>,
    storage_class: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct LegacyHttp {
    // celld reads these five from the response headers, not the envelope.
    #[serde(rename = "contentType")]
    _content_type: Option<String>,
    #[serde(rename = "contentEncoding")]
    _content_encoding: Option<String>,
    #[serde(rename = "contentLanguage")]
    _content_language: Option<String>,
    #[serde(rename = "contentDisposition")]
    _content_disposition: Option<String>,
    #[serde(rename = "cacheControl")]
    _cache_control: Option<String>,
    cache_expiry: Option<i64>,
}

impl CopyPlan {
    fn new(source: Source) -> Result<Self> {
        let etag = source
            .meta
            .e_tag
            .as_deref()
            .context("legacy R2 object has no ETag")?
            .trim_matches('"');
        let multipart = multipart_etag(etag);
        ensure!(
            source.meta.version.is_none()
                && (etag == source.body_md5 || multipart)
                && source.record.size <= 5 * 1024 * 1024 * 1024,
            "R2 publication supports only unversioned objects of at most 5 GiB with a content MD5 or multipart ETag"
        );
        let mut headers = source.attributes.headers.clone();
        ensure!(
            headers
                .remove("storage-class")
                .is_none_or(|class| class.eq_ignore_ascii_case("STANDARD")),
            "unsupported R2 storage class"
        );
        let mut user = source.attributes.user.clone();
        let envelope: LegacyEnvelope = match user.remove("celld-r2") {
            None => LegacyEnvelope {
                custom: user,
                ..Default::default()
            },
            Some(value) => {
                ensure!(
                    user.is_empty(),
                    "unexpected metadata alongside the legacy R2 envelope"
                );
                serde_json::from_str(&value)
                    .map_err(|_| anyhow::anyhow!("invalid legacy R2 metadata envelope"))?
            }
        };
        ensure!(
            envelope
                .storage_class
                .is_none_or(|class| class == "Standard"),
            "unsupported legacy R2 storage class"
        );
        let mut checksums = envelope.checksums;
        let md5 = checksums.remove("md5");
        ensure!(
            checksums.is_empty() && md5.as_ref().is_none_or(|md5| md5 == &source.body_md5),
            "unsupported legacy R2 checksums"
        );
        let uploaded = source.meta.last_modified.timestamp_millis();
        let safe_ms = |ms| (0..=9_007_199_254_740_991i64).contains(&ms);
        ensure!(
            safe_ms(uploaded) && envelope.http.cache_expiry.is_none_or(safe_ms),
            "unrepresentable legacy R2 timestamp"
        );
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct TargetEnvelope<'a> {
            version: &'a str,
            uploaded: i64,
            custom_metadata: BTreeMap<String, String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            cache_expiry: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            md5: Option<String>,
        }
        let envelope = serde_json::to_string(&TargetEnvelope {
            // celld uses the exact store ETag string for the version, while
            // its binding strips quotes only from `etag` and not `version`.
            version: source
                .meta
                .e_tag
                .as_deref()
                .context("legacy R2 object has no ETag")?,
            uploaded,
            custom_metadata: envelope.custom,
            cache_expiry: envelope.http.cache_expiry,
            md5,
        })?;
        let mut ascii = String::with_capacity(envelope.len());
        for ch in envelope.chars() {
            if ch.is_ascii() {
                ascii.push(ch);
            } else {
                use std::fmt::Write as _;
                for unit in ch.encode_utf16(&mut [0; 2]) {
                    write!(ascii, "\\u{unit:04x}")?;
                }
            }
        }
        ensure!(
            ascii.len() + "x-amz-meta-r2".len() <= 2048,
            "workerd R2 envelope exceeds S3 metadata limit"
        );
        ensure!(
            headers
                .values()
                .all(|value| http::HeaderValue::from_str(value).is_ok()),
            "legacy R2 content header cannot be sent losslessly"
        );
        let attributes = Attributes {
            headers,
            user: BTreeMap::from([("r2".to_owned(), ascii)]),
        };
        let destination = Key::parse(&source.record.destination_key)
            .map_err(|_| anyhow::anyhow!("invalid R2 destination path"))?;
        Ok(Self {
            source,
            destination,
            attributes,
            multipart,
        })
    }

    pub async fn check(
        &self,
        store: &dyn ObjectStore,
        inventoried: Option<&ObjectMeta>,
    ) -> Result<bool> {
        let Some(object) = bucket::get(store, &self.destination)
            .await
            .map_err(|_| anyhow::anyhow!("cannot read destination R2 object"))?
        else {
            return Ok(false);
        };
        ensure!(
            inventoried.is_none_or(|meta| same_version(&object.meta, meta)),
            "destination R2 object changed during verification"
        );
        let etag_ok = if self.multipart {
            object
                .meta
                .e_tag
                .as_deref()
                .map(|tag| tag.trim_matches('"'))
                == Some(self.source.body_md5.as_str())
        } else {
            object.meta.e_tag == self.source.meta.e_tag
        };
        ensure!(
            etag_ok && object.meta.size == self.source.record.size && object.meta.version.is_none(),
            "destination R2 size, ETag or version mismatch"
        );
        let mut attributes = attributes(&object)?;
        ensure!(
            attributes
                .headers
                .remove("storage-class")
                .is_none_or(|class| class.eq_ignore_ascii_case("STANDARD"))
                && attributes == self.attributes,
            "destination R2 metadata mismatch"
        );
        ensure!(
            hash(object, self.source.record.size).await?.0 == self.source.record.sha256,
            "destination R2 body checksum mismatch"
        );
        Ok(true)
    }
}

pub async fn destination_inventory(
    store: &dyn ObjectStore,
    app: &str,
    plans: &[CopyPlan],
) -> Result<Inventory> {
    let prefix = Key::from(format!("{app}/buckets"));
    let allowed = plans
        .iter()
        .map(|plan| &plan.destination)
        .collect::<BTreeSet<_>>();
    let mut listing = store.list(Some(&prefix));
    let mut records = BTreeMap::new();
    while let Some(meta) = listing
        .try_next()
        .await
        .map_err(|_| anyhow::anyhow!("cannot list destination R2 Prefix"))?
    {
        ensure!(
            allowed.contains(&meta.location) && meta.e_tag.is_some(),
            "unexpected or unversioned destination R2 key"
        );
        ensure!(
            records.insert(meta.location.clone(), meta).is_none(),
            "duplicate destination R2 key"
        );
    }
    Ok(records)
}

pub async fn verify(store: &dyn ObjectStore, app: &str, plans: &[CopyPlan]) -> Result<()> {
    let before = destination_inventory(store, app, plans).await?;
    ensure!(
        before.len() == plans.len(),
        "destination R2 object is missing"
    );
    for plan in plans {
        ensure!(
            plan.check(store, before.get(&plan.destination)).await?,
            "destination R2 object is missing"
        );
    }
    ensure!(
        before == destination_inventory(store, app, plans).await?,
        "destination R2 inventory changed during verification"
    );
    Ok(())
}

impl Copier {
    pub fn seaweed_single_gateway(endpoint: &str, bucket: &str, region: &str) -> Result<Self> {
        let endpoint =
            Url::parse(endpoint).map_err(|_| anyhow::anyhow!("invalid R2 copy endpoint"))?;
        ensure!(
            endpoint.path() == "/",
            "R2 copy endpoint must be an origin without a path"
        );
        let token = std::env::var("AWS_SESSION_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        ensure!(
            token
                .as_ref()
                .is_none_or(|token| http::HeaderValue::from_str(token).is_ok()),
            "invalid S3 session token header"
        );
        Ok(Self {
            endpoint,
            bucket: bucket.to_owned(),
            region: region.to_owned(),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(60))
                .build()
                .map_err(|_| anyhow::anyhow!("cannot configure R2 copy client"))?,
            credentials: AwsCredential {
                key_id: export::credential("AWS_ACCESS_KEY_ID")?,
                secret_key: export::credential("AWS_SECRET_ACCESS_KEY")?,
                token,
            },
        })
    }

    pub async fn install(
        &self,
        store: &dyn ObjectStore,
        plan: &CopyPlan,
        lease: &lease::Lease,
    ) -> Result<()> {
        if plan.check(store, None).await? {
            return Ok(());
        }
        let etag = plan
            .source
            .meta
            .e_tag
            .as_deref()
            .context("legacy R2 object has no ETag")?;
        if plan.multipart {
            return self.upload(store, plan, lease, etag).await;
        }
        let source = wire_path(&self.bucket, &plan.source.record.source_key);
        let url = self
            .endpoint
            .join(&wire_path(
                &self.bucket,
                &plan.source.record.destination_key,
            ))
            .map_err(|_| anyhow::anyhow!("invalid R2 CopyObject destination URL"))?;
        let mut headers = http::HeaderMap::new();
        for (name, value) in &plan.attributes.headers {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes())?,
                http::HeaderValue::from_str(value)?,
            );
        }
        headers.insert("if-none-match", http::HeaderValue::from_static("*"));
        headers.insert("x-amz-copy-source", http::HeaderValue::from_str(&source)?);
        headers.insert(
            "x-amz-copy-source-if-match",
            http::HeaderValue::from_str(etag)?,
        );
        headers.insert(
            "x-amz-metadata-directive",
            http::HeaderValue::from_static("REPLACE"),
        );
        headers.insert(
            "x-amz-meta-r2",
            http::HeaderValue::from_str(&plan.attributes.user["r2"])?,
        );
        let mut request = http::Request::builder()
            .method("PUT")
            .uri(url.as_str())
            .body(HttpRequestBody::empty())?;
        *request.headers_mut() = headers;
        AwsAuthorizer::new(&self.credentials, "s3", &self.region).authorize(&mut request, None);
        lease.check()?;
        // Do not infer success from status (CopyObject can return 200 with an
        // XML error). A lost response is also ambiguous until readback.
        let _ = self
            .client
            .put(url)
            .headers(request.into_parts().0.headers)
            .body(Vec::new())
            .send()
            .await;
        ensure!(
            plan.check(store, None).await?,
            "destination R2 copy was not confirmed"
        );
        Ok(())
    }
}

impl Copier {
    /// CopyObject would carry a multipart ETag over. Stream the source into one
    /// create-only PUT instead, guarded by the source ETag and Content-MD5.
    async fn upload(
        &self,
        store: &dyn ObjectStore,
        plan: &CopyPlan,
        lease: &lease::Lease,
        etag: &str,
    ) -> Result<()> {
        use base64::Engine as _;
        let object = store
            .get_opts(
                &plan.source.meta.location,
                GetOptions {
                    if_match: Some(etag.to_owned()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| anyhow::anyhow!("cannot read multipart legacy R2 object"))?;
        let url = self
            .endpoint
            .join(&wire_path(
                &self.bucket,
                &plan.source.record.destination_key,
            ))
            .map_err(|_| anyhow::anyhow!("invalid R2 destination URL"))?;
        let mut headers = http::HeaderMap::new();
        for (name, value) in &plan.attributes.headers {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes())?,
                http::HeaderValue::from_str(value)?,
            );
        }
        let md5: Vec<u8> = (0..16)
            .map(|i| u8::from_str_radix(&plan.source.body_md5[2 * i..2 * i + 2], 16))
            .collect::<Result<_, _>>()?;
        headers.insert("if-none-match", http::HeaderValue::from_static("*"));
        headers.insert(
            "content-md5",
            http::HeaderValue::from_str(&base64::engine::general_purpose::STANDARD.encode(md5))?,
        );
        headers.insert(
            "x-amz-meta-r2",
            http::HeaderValue::from_str(&plan.attributes.user["r2"])?,
        );
        let mut request = http::Request::builder()
            .method("PUT")
            .uri(url.as_str())
            .body(HttpRequestBody::empty())?;
        *request.headers_mut() = headers;
        // The body is streamed: sign headers only, not a payload hash.
        AwsAuthorizer::new(&self.credentials, "s3", &self.region)
            .with_sign_payload(false)
            .authorize(&mut request, None);
        lease.check()?;
        // As with CopyObject, only the readback decides success.
        let _ = self
            .client
            .put(url)
            .headers(request.into_parts().0.headers)
            .header(http::header::CONTENT_LENGTH, plan.source.record.size)
            .timeout(Duration::from_secs(3600))
            .body(reqwest::Body::wrap_stream(object.into_stream()))
            .send()
            .await;
        ensure!(
            plan.check(store, None).await?,
            "destination R2 upload was not confirmed"
        );
        Ok(())
    }
}

fn wire_path(bucket: &str, key: &str) -> String {
    const ENCODE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let path = key
        .split('/')
        .map(|part| utf8_percent_encode(part, ENCODE).to_string())
        .collect::<Vec<_>>()
        .join("/");
    format!("/{bucket}/{path}")
}
