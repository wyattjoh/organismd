//! `prefix` mode on MinIO: each App gets a MinIO user of its own whose
//! canned policy reaches only `<bucket>/<app>/`, created and removed through
//! MinIO's admin API (checked against MinIO RELEASE.2025-10-15T17-29-55Z
//! and madmin-go's `EncryptData`).

use std::time::{Duration, SystemTime};

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, StatusCode};
use ring::{aead, hmac, pbkdf2};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::{CredentialBackend, issued_name, prefix_policy};
use crate::config::{Config, Credentials};
use crate::token;

/// `prefix` on MinIO: a user and a canned policy per App, both named by
/// [`issued_name`], so a restarted daemon finds what it issued and two
/// Organisms sharing a MinIO never collide. A rotation alternates between
/// that user and a second one, `organism-<16 hex>-1`, under the same
/// policy, so revoking the App never has to list what it was issued. The
/// secret is new at each issue.
pub struct Prefix {
    admin: Admin,
    config: Config,
}

impl Prefix {
    /// The backend issuing through the admin API of `config`'s MinIO as
    /// `admin`.
    pub fn new(config: &Config, admin: Credentials) -> anyhow::Result<Self> {
        let endpoint = config.endpoint.as_deref().context("minio needs endpoint")?;
        Ok(Self {
            admin: Admin::new(endpoint, &config.region, admin)?,
            config: config.clone(),
        })
    }

    /// The App's two users: the one [`CredentialBackend::issue`] creates,
    /// and the one a rotation alternates with.
    fn users(&self, app: &str) -> [String; 2] {
        let name = issued_name(&self.config, app);
        let other = format!("{name}-1");
        [name, other]
    }

    /// Gives the App's user `user` a new secret and the App's policy.
    async fn put_key(&self, app: &str, user: String) -> anyhow::Result<Credentials> {
        let policy = issued_name(&self.config, app);
        let secret = token::hex(&token::random::<20>()?);
        self.admin
            .put_policy(&policy, &prefix_policy(&self.config.bucket, app))
            .await?;
        self.admin.put_user(&user, &secret).await?;
        self.admin.attach_policy(&user, &policy).await?;
        Ok(Credentials {
            access_key_id: user,
            secret_access_key: secret,
            session_token: None,
        })
    }
}

#[async_trait]
impl CredentialBackend for Prefix {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let [user, other] = self.users(app);
        self.admin.remove_user(&other).await?;
        self.put_key(app, user).await
    }

    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let store = crate::bucket::store(&self.config, credentials)?;
        super::probe(&store, app).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        for user in self.users(app) {
            self.admin.remove_user(&user).await?;
        }
        self.admin
            .remove_policy(&issued_name(&self.config, app))
            .await
    }

    async fn rotate(&self, app: &str, current: &Credentials) -> anyhow::Result<Credentials> {
        let [user, other] = self.users(app);
        let next = if current.access_key_id == user {
            other
        } else {
            user
        };
        self.put_key(app, next).await
    }

    async fn revoke_key(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let user = &credentials.access_key_id;
        anyhow::ensure!(
            self.users(app).contains(user),
            "MinIO user {user} is not one of App {app}'s"
        );
        self.admin.remove_user(user).await
    }

    fn rotates(&self) -> bool {
        true
    }

    fn store(&self) -> String {
        format!("MinIO at {}", self.admin.endpoint)
    }
}

/// RFC 3986's unreserved characters stay as they are; SigV4 encodes the rest.
pub(super) const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// madmin's PBKDF2 rounds and its AEAD id for PBKDF2 with AES-256-GCM, the
/// one of its three formats that needs no Argon2id.
const PBKDF2_ROUNDS: u32 = 8192;
const PBKDF2_AES_GCM: u8 = 0x02;
/// sio-go's fragment size: a payload is sealed in fragments of this much.
const SIO_BUF_SIZE: usize = 1 << 14;

/// MinIO's admin API, called as the admin identity.
pub struct Admin {
    http: reqwest::Client,
    endpoint: String,
    region: String,
    credentials: Credentials,
}

impl Admin {
    pub fn new(endpoint: &str, region: &str, credentials: Credentials) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the MinIO admin client")?;
        Ok(Self {
            http,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            region: region.to_string(),
            credentials,
        })
    }

    /// Creates or replaces the canned policy `name`.
    pub async fn put_policy(&self, name: &str, policy: &serde_json::Value) -> anyhow::Result<()> {
        let body = serde_json::to_vec(policy)?;
        self.call(Method::PUT, "add-canned-policy", &[("name", name)], body)
            .await
            .with_context(|| format!("create MinIO policy {name}"))
    }

    /// Creates the user `access_key`, or replaces its secret, enabled.
    pub async fn put_user(&self, access_key: &str, secret_key: &str) -> anyhow::Result<()> {
        let request = json!({ "secretKey": secret_key, "status": "enabled" });
        let body = encrypt(
            &self.credentials.secret_access_key,
            &serde_json::to_vec(&request)?,
        )?;
        self.call(Method::PUT, "add-user", &[("accessKey", access_key)], body)
            .await
            .with_context(|| format!("create MinIO user {access_key}"))
    }

    /// Gives the user `access_key` exactly the canned policy `policy`.
    pub async fn attach_policy(&self, access_key: &str, policy: &str) -> anyhow::Result<()> {
        let query = [
            ("isGroup", "false"),
            ("policyName", policy),
            ("userOrGroup", access_key),
        ];
        self.call(Method::PUT, "set-user-or-group-policy", &query, Vec::new())
            .await
            .with_context(|| format!("attach MinIO policy {policy} to user {access_key}"))
    }

    /// Removes the user `access_key`; one that doesn't exist counts as
    /// removed.
    pub async fn remove_user(&self, access_key: &str) -> anyhow::Result<()> {
        let removed = self
            .call(
                Method::DELETE,
                "remove-user",
                &[("accessKey", access_key)],
                Vec::new(),
            )
            .await;
        absent_ok(removed).with_context(|| format!("remove MinIO user {access_key}"))
    }

    /// Removes the canned policy `name`; one that doesn't exist counts as
    /// removed.
    pub async fn remove_policy(&self, name: &str) -> anyhow::Result<()> {
        let removed = self
            .call(
                Method::DELETE,
                "remove-canned-policy",
                &[("name", name)],
                Vec::new(),
            )
            .await;
        absent_ok(removed).with_context(|| format!("remove MinIO policy {name}"))
    }

    /// Sends one signed admin request; `query` must be sorted by name.
    async fn call(
        &self,
        method: Method,
        api: &str,
        query: &[(&str, &str)],
        body: Vec<u8>,
    ) -> anyhow::Result<()> {
        let path = format!("/minio/admin/v3/{api}");
        let query = query
            .iter()
            .map(|(name, value)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(name, UNRESERVED),
                    utf8_percent_encode(value, UNRESERVED)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let url = reqwest::Url::parse(&format!("{}{path}?{query}", self.endpoint))
            .context("build the MinIO admin URL")?;
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            (None, _) => bail!("the MinIO endpoint {} names no host", self.endpoint),
        };
        let signed = sign(
            &SignedRequest {
                method: method.as_str(),
                path: &path,
                query: &query,
                host: &host,
                body: &body,
                region: &self.region,
                service: "s3",
                credentials: &self.credentials,
            },
            SystemTime::now(),
        );
        let mut request = self.http.request(method, url).body(body);
        for (name, value) in signed {
            request = request.header(name, value);
        }
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let text = response.text().await.unwrap_or_default();
        Err(AdminError { status, text }.into())
    }
}

/// A refused admin request: MinIO's status and its JSON error.
#[derive(Debug)]
struct AdminError {
    status: StatusCode,
    text: String,
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MinIO answered {}: {}", self.status, self.text.trim())
    }
}

impl std::error::Error for AdminError {}

/// `result`, with a 404 for a user or policy that doesn't exist made Ok.
fn absent_ok(result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(error)
            if error
                .downcast_ref::<AdminError>()
                .is_some_and(|error| error.status == StatusCode::NOT_FOUND) =>
        {
            Ok(())
        }
        result => result,
    }
}

pub(super) struct SignedRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// Already canonical: encoded and sorted.
    pub query: &'a str,
    pub host: &'a str,
    pub body: &'a [u8],
    pub region: &'a str,
    /// The signing service: `s3` for MinIO's admin API, `iam` for AWS IAM.
    pub service: &'a str,
    pub credentials: &'a Credentials,
}

/// The headers that sign `request` with AWS Signature Version 4, as MinIO's
/// admin API and AWS IAM check them.
pub(super) fn sign(request: &SignedRequest<'_>, now: SystemTime) -> Vec<(&'static str, String)> {
    let payload = token::hex(&Sha256::digest(request.body));
    sign_payload(request, payload, Vec::new(), now)
}

/// [`sign`] for a body that is streamed, and so not hashed, and with the
/// request's own `x-amz-` headers, which must all be signed.
pub(super) fn sign_unsigned_payload(
    request: &SignedRequest<'_>,
    own: Vec<(String, String)>,
    now: SystemTime,
) -> Vec<(&'static str, String)> {
    sign_payload(request, "UNSIGNED-PAYLOAD".into(), own, now)
}

fn sign_payload(
    request: &SignedRequest<'_>,
    payload: String,
    own: Vec<(String, String)>,
    now: SystemTime,
) -> Vec<(&'static str, String)> {
    let (date, stamp) = amz_date(now);
    let mut added = vec![
        ("x-amz-content-sha256", payload.clone()),
        ("x-amz-date", stamp.clone()),
    ];
    if let Some(token) = &request.credentials.session_token {
        added.push(("x-amz-security-token", token.clone()));
    }
    let mut headers = own;
    headers.push(("host".into(), request.host.to_string()));
    headers.extend((added.iter()).map(|(name, value)| (name.to_string(), value.clone())));
    headers.sort();
    let names = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| {
            let words: Vec<_> = value.split(' ').filter(|word| !word.is_empty()).collect();
            format!("{name}:{}\n", words.join(" "))
        })
        .collect();
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{names}\n{payload}",
        request.method, request.path, request.query
    );
    let scope = format!("{date}/{}/{}/aws4_request", request.region, request.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        token::hex(&Sha256::digest(canonical.as_bytes()))
    );
    let mac = |key: &[u8], data: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
    };
    let secret = format!("AWS4{}", request.credentials.secret_access_key);
    let key = mac(secret.as_bytes(), &date);
    let key = mac(key.as_ref(), request.region);
    let key = mac(key.as_ref(), request.service);
    let key = mac(key.as_ref(), "aws4_request");
    let signature = token::hex(mac(key.as_ref(), &to_sign).as_ref());
    added.push((
        "authorization",
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
            request.credentials.access_key_id
        ),
    ));
    added
}

/// `now` as SigV4's date (`YYYYMMDD`) and timestamp (`YYYYMMDDTHHMMSSZ`).
pub(super) fn amz_date(now: SystemTime) -> (String, String) {
    let seconds = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!(
        "{date}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    (date, stamp)
}

/// Encrypts `data` to `password` as madmin's `EncryptData` does, in its
/// PBKDF2 and AES-256-GCM form: `salt (32) | id (1) | nonce (8) | sio-go
/// stream`. The stream seals `data` in fragments of [`SIO_BUF_SIZE`], the
/// last one flagged, each with the tag that sealing nothing under sequence
/// number 0 produced as its associated data.
fn encrypt(password: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let salt = token::random::<32>()?;
    let nonce = token::random::<8>()?;
    let mut key = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZeroU32::new(PBKDF2_ROUNDS).expect("nonzero"),
        &salt,
        password.as_bytes(),
        &mut key,
    );
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_256_GCM, &key).map_err(|_| anyhow::anyhow!("AES key"))?,
    );
    let nonce_for = |sequence: u32| {
        let mut bytes = [0; aead::NONCE_LEN];
        bytes[..8].copy_from_slice(&nonce);
        bytes[8..].copy_from_slice(&sequence.to_le_bytes());
        aead::Nonce::assume_unique_for_key(bytes)
    };
    let seal = |sequence: u32, associated: &[u8], plaintext: &[u8]| {
        let mut sealed = plaintext.to_vec();
        key.seal_in_place_append_tag(
            nonce_for(sequence),
            aead::Aad::from(associated),
            &mut sealed,
        )
        .map_err(|_| anyhow::anyhow!("seal a MinIO admin payload"))
        .map(|()| sealed)
    };
    let mut associated = vec![0x00];
    associated.extend(seal(0, &[], &[])?);

    let mut out = Vec::with_capacity(41 + data.len() + 16 * (data.len() / SIO_BUF_SIZE + 1));
    out.extend_from_slice(&salt);
    out.push(PBKDF2_AES_GCM);
    out.extend_from_slice(&nonce);
    // Every fragment but the last is full; the last holds the rest, which
    // is a full one when the length is a multiple of the fragment size.
    let full = data.len().saturating_sub(1) / SIO_BUF_SIZE;
    let mut sequence = 1;
    for fragment in data[..full * SIO_BUF_SIZE].chunks(SIO_BUF_SIZE) {
        out.extend(seal(sequence, &associated, fragment)?);
        sequence += 1;
    }
    associated[0] = 0x80;
    out.extend(seal(sequence, &associated, &data[full * SIO_BUF_SIZE..])?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_as_aws_does() {
        // The "GET Bucket Lifecycle" example of AWS's S3 SigV4 docs, with
        // the signature they publish.
        let credentials = Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let request = SignedRequest {
            method: "GET",
            path: "/",
            query: "lifecycle=",
            host: "examplebucket.s3.amazonaws.com",
            body: b"",
            region: "us-east-1",
            service: "s3",
            credentials: &credentials,
        };
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_369_353_600);
        let headers = sign(&request, at);
        let authorization = &headers
            .iter()
            .find(|(name, _)| *name == "authorization")
            .unwrap()
            .1;
        assert_eq!(
            authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
    }
}
