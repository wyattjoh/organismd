//! `prefix` mode on SeaweedFS: each App gets an IAM user of its own with an
//! inline policy that reaches only `<bucket>/<app>/`, created and removed
//! through the embedded IAM API on the S3 port (checked against SeaweedFS
//! 4.32, 4.38 and 4.53, run with `-s3.iam.readOnly=false`).

use std::time::{Duration, SystemTime};

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use percent_encoding::utf8_percent_encode;
use reqwest::StatusCode;

use super::CredentialBackend;
use super::aws::elements;
use super::minio::{SignedRequest, UNRESERVED, sign};
use crate::config::{Config, Credentials};

/// SeaweedFS's embedded IAM API, called as the admin identity.
pub struct Iam {
    http: reqwest::Client,
    endpoint: String,
    region: String,
    credentials: Credentials,
}

impl Iam {
    pub fn new(endpoint: &str, region: &str, credentials: Credentials) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the SeaweedFS IAM client")?;
        Ok(Self {
            http,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            region: region.to_string(),
            credentials,
        })
    }

    /// Creates the user `name`, with no access key and no policy.
    async fn create_user(&self, name: &str) -> anyhow::Result<()> {
        self.call("CreateUser", &[("UserName", name)])
            .await
            .map(drop)
            .with_context(|| format!("create SeaweedFS user {name}"))
    }

    /// Gives the user `name` the inline policy `policy`, replacing one of
    /// that name.
    async fn put_user_policy(&self, name: &str, policy: &serde_json::Value) -> anyhow::Result<()> {
        let document = policy.to_string();
        let params = [
            ("UserName", name),
            ("PolicyName", POLICY),
            ("PolicyDocument", document.as_str()),
        ];
        self.call("PutUserPolicy", &params)
            .await
            .map(drop)
            .with_context(|| format!("put SeaweedFS user {name}'s policy"))
    }

    /// The ids of the user `name`'s access keys; none when the user doesn't
    /// exist.
    async fn access_keys(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let listed = self.call("ListAccessKeys", &[("UserName", name)]).await;
        let body = match listed {
            Err(error) if is_absent(&error) => return Ok(Vec::new()),
            result => {
                result.with_context(|| format!("list SeaweedFS user {name}'s access keys"))?
            }
        };
        Ok(elements(&body, "AccessKeyId"))
    }

    /// Creates an access key for the user `name`.
    async fn create_access_key(&self, name: &str) -> anyhow::Result<Credentials> {
        let response = self
            .call("CreateAccessKey", &[("UserName", name)])
            .await
            .with_context(|| format!("create SeaweedFS user {name}'s access key"))?;
        access_key(&response)
    }

    /// Deletes the user `name`'s access key `key`; one that doesn't exist
    /// counts as deleted.
    async fn delete_access_key(&self, name: &str, key: &str) -> anyhow::Result<()> {
        let removed = self
            .call(
                "DeleteAccessKey",
                &[("UserName", name), ("AccessKeyId", key)],
            )
            .await;
        absent_ok(removed)
            .with_context(|| format!("delete SeaweedFS user {name}'s access key {key}"))
    }

    /// Removes the user `name`'s inline policy; a user that doesn't exist
    /// counts as having none.
    async fn delete_user_policy(&self, name: &str) -> anyhow::Result<()> {
        let removed = self
            .call(
                "DeleteUserPolicy",
                &[("UserName", name), ("PolicyName", POLICY)],
            )
            .await;
        absent_ok(removed).with_context(|| format!("delete SeaweedFS user {name}'s policy"))
    }

    /// Removes the user `name`, which must hold no access keys (SeaweedFS
    /// 4.53 refuses with `DeleteConflict` otherwise); one that doesn't exist
    /// counts as removed.
    async fn delete_user(&self, name: &str) -> anyhow::Result<()> {
        let removed = self.call("DeleteUser", &[("UserName", name)]).await;
        absent_ok(removed).with_context(|| format!("delete SeaweedFS user {name}"))
    }

    /// Sends one signed IAM action and answers its XML body.
    async fn call(&self, action: &str, params: &[(&str, &str)]) -> anyhow::Result<String> {
        let body = form(action, params);
        let url = reqwest::Url::parse(&format!("{}/", self.endpoint))
            .context("build the SeaweedFS IAM URL")?;
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            (None, _) => bail!("the SeaweedFS endpoint {} names no host", self.endpoint),
        };
        let signed = sign(
            &SignedRequest {
                method: "POST",
                path: "/",
                query: "",
                host: &host,
                body: body.as_bytes(),
                region: &self.region,
                service: "s3",
                credentials: &self.credentials,
            },
            SystemTime::now(),
        );
        let mut request = self
            .http
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body);
        for (name, value) in signed {
            request = request.header(name, value);
        }
        let response = request.send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if status.is_success() {
            return Ok(text);
        }
        Err(IamError { status, text }.into())
    }
}

/// The name of the inline policy each App's user holds.
const POLICY: &str = "organism-prefix";

/// `prefix` on SeaweedFS: an IAM user per App, named as MinIO's are, with
/// the inline [`super::prefix_policy`] and one access key, or two while a
/// rotation runs. Issuing replaces the user, so an earlier key stops
/// working.
pub struct Prefix {
    iam: Iam,
    config: Config,
}

impl Prefix {
    pub fn new(config: &Config, admin: Credentials) -> anyhow::Result<Self> {
        let endpoint = config
            .endpoint
            .as_deref()
            .context("seaweedfs needs endpoint")?;
        Ok(Self {
            iam: Iam::new(endpoint, &config.region, admin)?,
            config: config.clone(),
        })
    }
}

#[async_trait]
impl CredentialBackend for Prefix {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let name = super::issued_name(&self.config, app);
        self.revoke(app).await?;
        self.iam.create_user(&name).await?;
        // The policy goes on before the key exists, so the key never works
        // unconfined.
        self.iam
            .put_user_policy(&name, &super::prefix_policy(&self.config.bucket, app))
            .await?;
        self.iam.create_access_key(&name).await
    }

    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let store = crate::bucket::store(&self.config, credentials)?;
        super::probe(&store, app).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let name = super::issued_name(&self.config, app);
        for key in self.iam.access_keys(&name).await? {
            self.iam.delete_access_key(&name, &key).await?;
        }
        self.iam.delete_user_policy(&name).await?;
        self.iam.delete_user(&name).await
    }

    /// A second access key of the App's user, under the same policy.
    async fn rotate(&self, app: &str, _current: &Credentials) -> anyhow::Result<Credentials> {
        let name = super::issued_name(&self.config, app);
        self.iam.create_access_key(&name).await
    }

    /// Deletes the key only as the App's user's, so no other user's key is
    /// ever deleted.
    async fn revoke_key(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let name = super::issued_name(&self.config, app);
        self.iam
            .delete_access_key(&name, &credentials.access_key_id)
            .await
    }

    fn rotates(&self) -> bool {
        true
    }

    fn store(&self) -> String {
        format!("SeaweedFS at {}", self.iam.endpoint)
    }
}

/// A refused IAM action: SeaweedFS's status and its XML error.
#[derive(Debug)]
struct IamError {
    status: StatusCode,
    text: String,
}

impl std::fmt::Display for IamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SeaweedFS answered {}: {}",
            self.status,
            self.text.trim()
        )
    }
}

impl std::error::Error for IamError {}

/// `result`, with a 404 (`NoSuchEntity`) for a user that doesn't exist made
/// Ok.
fn absent_ok<T>(result: anyhow::Result<T>) -> anyhow::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error) if is_absent(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether `error` is SeaweedFS's 404 (`NoSuchEntity`).
fn is_absent(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<IamError>()
        .is_some_and(|error| error.status == StatusCode::NOT_FOUND)
}

/// The form body of the IAM action `action` with `params`.
fn form(action: &str, params: &[(&str, &str)]) -> String {
    [("Action", action), ("Version", "2010-05-08")]
        .iter()
        .chain(params)
        .map(|(name, value)| format!("{name}={}", utf8_percent_encode(value, UNRESERVED)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The access key a `CreateAccessKey` response carries.
fn access_key(response: &str) -> anyhow::Result<Credentials> {
    let field = |name: &str| {
        let open = format!("<{name}>");
        let start = response.find(&open)? + open.len();
        let end = start + response[start..].find(&format!("</{name}>"))?;
        Some(unescape(&response[start..end]))
    };
    let (Some(access_key_id), Some(secret_access_key)) =
        (field("AccessKeyId"), field("SecretAccessKey"))
    else {
        // Never the answer itself, which may carry a secret.
        bail!("SeaweedFS's CreateAccessKey answer carries no access key id and secret");
    };
    Ok(Credentials {
        access_key_id,
        secret_access_key,
        session_token: None,
    })
}

/// `text` with XML's predefined entities replaced.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_an_action_as_a_form() {
        let policy = super::super::prefix_policy("organism", "web");
        let body = form(
            "PutUserPolicy",
            &[
                ("UserName", "organism-0123456789abcdef"),
                ("PolicyName", "prefix"),
                ("PolicyDocument", &policy.to_string()),
            ],
        );
        assert_eq!(
            body,
            "Action=PutUserPolicy&Version=2010-05-08&UserName=organism-0123456789abcdef&PolicyName=prefix&PolicyDocument=%7B%22Statement%22%3A%5B%7B%22Action%22%3A%5B%22s3%3AGetObject%22%2C%22s3%3APutObject%22%2C%22s3%3ADeleteObject%22%2C%22s3%3AAbortMultipartUpload%22%5D%2C%22Effect%22%3A%22Allow%22%2C%22Resource%22%3A%5B%22arn%3Aaws%3As3%3A%3A%3Aorganism%2Fweb%2F%2A%22%5D%7D%2C%7B%22Action%22%3A%5B%22s3%3AListBucket%22%5D%2C%22Condition%22%3A%7B%22StringLike%22%3A%7B%22s3%3Aprefix%22%3A%5B%22web%2F%2A%22%5D%7D%7D%2C%22Effect%22%3A%22Allow%22%2C%22Resource%22%3A%5B%22arn%3Aaws%3As3%3A%3A%3Aorganism%22%5D%7D%5D%2C%22Version%22%3A%222012-10-17%22%7D"
        );
    }

    #[test]
    fn reads_the_issued_access_key() {
        let response = r#"<?xml version="1.0" encoding="UTF-8"?>
<CreateAccessKeyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><CreateAccessKeyResult><AccessKey><UserName>organism-0123456789abcdef</UserName><AccessKeyId>AKIAQ2ZB7RJ5XMNPKW4D</AccessKeyId><Status>Active</Status><SecretAccessKey>a/b+c&amp;d</SecretAccessKey></AccessKey></CreateAccessKeyResult><ResponseMetadata><RequestId>1</RequestId></ResponseMetadata></CreateAccessKeyResponse>"#;
        let credentials = access_key(response).unwrap();
        assert_eq!(credentials.access_key_id, "AKIAQ2ZB7RJ5XMNPKW4D");
        assert_eq!(credentials.secret_access_key, "a/b+c&d");
        assert_eq!(credentials.session_token, None);
        assert!(access_key("<CreateAccessKeyResponse/>").is_err());
        // An answer cut short never carries its secret into the error.
        let error = access_key("<SecretAccessKey>s3cr3t</SecretAccessKey>")
            .err()
            .unwrap();
        assert!(!error.to_string().contains("s3cr3t"), "{error}");
    }

    /// Each request's form parameters.
    type Requests = std::sync::Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>;

    /// A stand-in for SeaweedFS's embedded IAM API that answers each
    /// request with the next recorded response and keeps its form.
    async fn fake_iam(responses: Vec<(u16, &'static str)>) -> (Prefix, Requests) {
        use axum::extract::State;
        type Shared = (
            Requests,
            std::sync::Arc<std::sync::Mutex<std::vec::IntoIter<(u16, &'static str)>>>,
        );
        async fn answer(
            State((requests, responses)): State<Shared>,
            body: String,
        ) -> (axum::http::StatusCode, &'static str) {
            let form = body
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(name, value)| {
                    let decode = |s: &str| {
                        percent_encoding::percent_decode_str(s)
                            .decode_utf8_lossy()
                            .into_owned()
                    };
                    (decode(name), decode(value))
                })
                .collect();
            requests.lock().unwrap().push(form);
            let (status, body) =
                (responses.lock().unwrap().next()).expect("a recorded response for every request");
            (axum::http::StatusCode::from_u16(status).unwrap(), body)
        }
        let requests = Requests::default();
        let state: Shared = (
            requests.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(responses.into_iter())),
        );
        let router = axum::Router::new()
            .route("/", axum::routing::post(answer))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, router).into_future());
        let config = crate::config::Config::parse(&format!(
            r#"{{ "bucket": "organism", "endpoint": "{endpoint}", "celld": {{ "version": "0.6.3" }}, "budget": {{ "memoryMb": 4096, "placementWeight": 8 }} }}"#
        ))
        .unwrap();
        (Prefix::new(&config, Weed::admin()).unwrap(), requests)
    }

    fn param(form: &[(String, String)], name: &str) -> String {
        (form.iter().find(|(key, _)| key == name))
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| panic!("no {name} in {form:?}"))
    }

    const CREATED_KEY: &str = r#"<CreateAccessKeyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><CreateAccessKeyResult><AccessKey><UserName>organism-0123456789abcdef</UserName><AccessKeyId>AKIASECONDKEY</AccessKeyId><Status>Active</Status><SecretAccessKey>second-secret</SecretAccessKey></AccessKey></CreateAccessKeyResult><ResponseMetadata><RequestId>1</RequestId></ResponseMetadata></CreateAccessKeyResponse>"#;
    const DELETED_KEY: &str = r#"<DeleteAccessKeyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><ResponseMetadata><RequestId>2</RequestId></ResponseMetadata></DeleteAccessKeyResponse>"#;
    const NO_SUCH_ENTITY: &str = r#"<ErrorResponse><Error><Code>NoSuchEntity</Code><Message>the access key was not found</Message></Error></ErrorResponse>"#;

    #[tokio::test]
    async fn rotates_onto_a_second_key_of_the_apps_user() {
        let (backend, requests) = fake_iam(vec![
            (200, CREATED_KEY),
            (200, DELETED_KEY),
            (404, NO_SUCH_ENTITY),
        ])
        .await;
        assert!(backend.rotates());
        let old = Credentials {
            access_key_id: "AKIAOLDKEY".into(),
            secret_access_key: "old-secret".into(),
            session_token: None,
        };
        let new = backend.rotate("web", &old).await.unwrap();
        assert_eq!(new.access_key_id, "AKIASECONDKEY");
        assert_eq!(new.secret_access_key, "second-secret");
        backend.revoke_key("web", &old).await.unwrap();
        // A key already gone counts as revoked.
        backend.revoke_key("web", &old).await.unwrap();

        let requests = requests.lock().unwrap();
        let actions: Vec<_> = requests.iter().map(|form| param(form, "Action")).collect();
        assert_eq!(
            actions,
            ["CreateAccessKey", "DeleteAccessKey", "DeleteAccessKey"]
        );
        let user = param(&requests[0], "UserName");
        assert_eq!(user, super::super::issued_name(&backend.config, "web"));
        assert_eq!(param(&requests[1], "UserName"), user);
        assert_eq!(param(&requests[1], "AccessKeyId"), "AKIAOLDKEY");
    }

    const LISTED_TWO_KEYS: &str = r#"<ListAccessKeysResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><ListAccessKeysResult><AccessKeyMetadata><member><UserName>organism-0123456789abcdef</UserName><AccessKeyId>AKIAFIRSTKEY</AccessKeyId><Status>Active</Status></member><member><UserName>organism-0123456789abcdef</UserName><AccessKeyId>AKIASECONDKEY</AccessKeyId><Status>Active</Status></member></AccessKeyMetadata><IsTruncated>false</IsTruncated></ListAccessKeysResult></ListAccessKeysResponse>"#;
    const DELETED_POLICY: &str = r#"<DeleteUserPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><ResponseMetadata><RequestId>3</RequestId></ResponseMetadata></DeleteUserPolicyResponse>"#;
    const DELETED_USER: &str = r#"<DeleteUserResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/"><ResponseMetadata><RequestId>4</RequestId></ResponseMetadata></DeleteUserResponse>"#;

    /// SeaweedFS 4.53 refuses to delete a user that still holds a key, so
    /// revoking deletes every key first; a user that doesn't exist has none.
    #[tokio::test]
    async fn revokes_the_keys_before_the_user() {
        let (backend, requests) = fake_iam(vec![
            (200, LISTED_TWO_KEYS),
            (200, DELETED_KEY),
            (200, DELETED_KEY),
            (200, DELETED_POLICY),
            (200, DELETED_USER),
            (404, NO_SUCH_ENTITY),
            (404, NO_SUCH_ENTITY),
            (404, NO_SUCH_ENTITY),
        ])
        .await;
        backend.revoke("web").await.unwrap();
        backend.revoke("web").await.unwrap();

        let requests = requests.lock().unwrap();
        let actions: Vec<_> = requests.iter().map(|form| param(form, "Action")).collect();
        assert_eq!(
            actions,
            [
                "ListAccessKeys",
                "DeleteAccessKey",
                "DeleteAccessKey",
                "DeleteUserPolicy",
                "DeleteUser",
                "ListAccessKeys",
                "DeleteUserPolicy",
                "DeleteUser"
            ]
        );
        assert_eq!(param(&requests[1], "AccessKeyId"), "AKIAFIRSTKEY");
        assert_eq!(param(&requests[2], "AccessKeyId"), "AKIASECONDKEY");
        let user = super::super::issued_name(&backend.config, "web");
        assert!(requests.iter().all(|form| param(form, "UserName") == user));
    }

    /// A SeaweedFS server run from the `weed` binary `ORGANISM_TEST_WEED`
    /// names, else the one on `PATH`, with an admin identity and the
    /// embedded IAM API open to writes. Killed when dropped.
    struct Weed {
        child: std::process::Child,
        endpoint: String,
        _dir: tempfile::TempDir,
    }

    impl Weed {
        const ADMIN: (&str, &str) = ("organism-admin", "organism-admin-secret");

        fn binary() -> Option<std::path::PathBuf> {
            if let Some(path) = std::env::var_os("ORGANISM_TEST_WEED") {
                return Some(path.into());
            }
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join("weed"))
                .filter(|path| path.is_file())
                // A version manager's shim is a file even when no SeaweedFS
                // is installed behind it, so only a `weed` that runs counts.
                .find(|path| {
                    std::process::Command::new(path)
                        .arg("version")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|status| status.success())
                })
        }

        async fn start(weed: &std::path::Path) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("s3.json");
            std::fs::write(
                &config,
                serde_json::json!({ "identities": [{
                    "name": "admin",
                    "credentials": [{ "accessKey": Self::ADMIN.0, "secretKey": Self::ADMIN.1 }],
                    "actions": ["Admin", "Read", "Write", "List", "Tagging"],
                }] })
                .to_string(),
            )
            .unwrap();
            let ports: Vec<u16> = (0..8)
                .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                .collect::<Vec<_>>()
                .iter()
                .map(|listener| listener.local_addr().unwrap().port())
                .collect();
            let data = dir.path().join("data");
            std::fs::create_dir(&data).unwrap();
            let child = std::process::Command::new(weed)
                .arg("server")
                .arg(format!("-dir={}", data.display()))
                .args(["-ip=127.0.0.1", "-ip.bind=127.0.0.1"])
                .arg(format!("-master.port={}", ports[0]))
                .arg(format!("-master.port.grpc={}", ports[1]))
                .arg(format!("-volume.port={}", ports[2]))
                .arg(format!("-volume.port.grpc={}", ports[3]))
                .arg(format!("-filer.port={}", ports[4]))
                .arg(format!("-filer.port.grpc={}", ports[5]))
                .args(["-s3", "-s3.iam", "-s3.iam.readOnly=false"])
                .arg(format!("-s3.port={}", ports[6]))
                .arg(format!("-s3.port.grpc={}", ports[7]))
                .arg(format!("-s3.config={}", config.display()))
                .args(["-master.volumeSizeLimitMB=64", "-volume.max=10"])
                .stdout(std::fs::File::create(dir.path().join("weed.log")).unwrap())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let weed = Self {
                child,
                endpoint: format!("http://127.0.0.1:{}", ports[6]),
                _dir: dir,
            };
            let http = reqwest::Client::new();
            for _ in 0..120 {
                if http.get(&weed.endpoint).send().await.is_ok() {
                    return weed;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            panic!("SeaweedFS didn't answer on {} within 60 s", weed.endpoint);
        }

        fn admin() -> Credentials {
            Credentials {
                access_key_id: Self::ADMIN.0.into(),
                secret_access_key: Self::ADMIN.1.into(),
                session_token: None,
            }
        }
    }

    impl Drop for Weed {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn denied<T: std::fmt::Debug>(result: object_store::Result<T>) -> bool {
        match result {
            Err(
                object_store::Error::PermissionDenied { .. }
                | object_store::Error::Unauthenticated { .. },
            ) => true,
            Err(error) => {
                let text = error.to_string();
                text.contains("403 Forbidden") || text.contains("AccessDenied")
            }
            Ok(_) => false,
        }
    }

    /// A key SeaweedFS issues reaches its App's Prefix and is refused
    /// everywhere else for reads, writes and listings; a reissue replaces
    /// it and a revoke cuts it off. Skipped without a `weed` binary.
    #[tokio::test]
    async fn issued_keys_stay_in_their_prefix_on_seaweedfs() {
        use object_store::path::Path;
        use object_store::{ObjectStore as _, ObjectStoreExt as _, PutPayload};

        let Some(binary) = Weed::binary() else {
            eprintln!("SKIPPED issued_keys_stay_in_their_prefix_on_seaweedfs: no weed binary");
            return;
        };
        let weed = Weed::start(&binary).await;
        let config = crate::config::Config::parse(&format!(
            r#"{{ "bucket": "organism", "endpoint": "{}", "celld": {{ "version": "0.6.3" }}, "budget": {{ "memoryMb": 4096, "placementWeight": 8 }} }}"#,
            weed.endpoint
        ))
        .unwrap();
        let admin = crate::bucket::store(&config, &Weed::admin()).unwrap();
        create_bucket(&weed.endpoint, &config.region, &config.bucket).await;
        for key in [
            "_organism/apps/web.json",
            "web_/seed",
            "other/seed",
            "web/seed",
        ] {
            admin
                .put(&Path::from(key), PutPayload::from_static(b"seed"))
                .await
                .unwrap();
        }

        let backend = Prefix::new(&config, Weed::admin()).unwrap();
        let first = backend.issue("web").await.unwrap();
        let credentials = backend.issue("web").await.unwrap();
        assert_ne!(first.access_key_id, credentials.access_key_id);
        backend.probe("web", &credentials).await.unwrap();

        let scoped = crate::bucket::store(&config, &credentials).unwrap();
        let stale = crate::bucket::store(&config, &first).unwrap();
        assert!(denied(stale.get(&Path::from("web/seed")).await));
        scoped.get(&Path::from("web/seed")).await.unwrap();
        for key in ["_organism/apps/web.json", "web_/seed", "other/seed"] {
            let path = Path::from(key);
            assert!(denied(scoped.get(&path).await), "read {key}");
            assert!(denied(scoped.head(&path).await), "head {key}");
            assert!(
                denied(scoped.put(&path, PutPayload::from_static(b"x")).await),
                "write {key}"
            );
            assert!(denied(scoped.delete(&path).await), "delete {key}");
        }
        for prefix in [None, Some("_organism"), Some("other"), Some("web_")] {
            let listed = scoped
                .list_with_delimiter(prefix.map(Path::from).as_ref())
                .await;
            assert!(denied(listed), "list {prefix:?}");
        }
        assert_eq!(
            admin
                .get(&Path::from("other/seed"))
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            "seed"
        );

        // A rotation's second key works beside the first, under the same
        // policy, until the first alone is revoked.
        let rotated = backend.rotate("web", &credentials).await.unwrap();
        backend.probe("web", &rotated).await.unwrap();
        scoped.get(&Path::from("web/seed")).await.unwrap();
        backend.revoke_key("web", &credentials).await.unwrap();
        assert!(denied(scoped.get(&Path::from("web/seed")).await));
        let scoped = crate::bucket::store(&config, &rotated).unwrap();
        scoped.get(&Path::from("web/seed")).await.unwrap();
        assert!(denied(scoped.get(&Path::from("other/seed")).await));

        backend.revoke("web").await.unwrap();
        backend.revoke("web").await.unwrap();
        assert!(denied(scoped.get(&Path::from("web/seed")).await));
    }

    /// Creates `bucket` as the admin identity.
    async fn create_bucket(endpoint: &str, region: &str, bucket: &str) {
        let path = format!("/{bucket}");
        let host = endpoint.trim_start_matches("http://");
        let headers = super::super::minio::sign(
            &super::super::minio::SignedRequest {
                method: "PUT",
                path: &path,
                query: "",
                host,
                body: b"",
                region,
                service: "s3",
                credentials: &Weed::admin(),
            },
            std::time::SystemTime::now(),
        );
        let mut request = reqwest::Client::new().put(format!("{endpoint}{path}"));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await.unwrap();
        assert!(response.status().is_success(), "{response:?}");
    }
}
