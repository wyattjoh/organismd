//! `prefix` mode on AWS S3: each App gets an IAM user of its own, under the
//! path `/organism/`, with an inline policy that reaches only
//! `<bucket>/<app>/` and one access key, created and removed through IAM's
//! Query API (version 2010-05-08), signed as MinIO's admin calls are.

use std::time::{Duration, SystemTime};

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use percent_encoding::utf8_percent_encode;
use reqwest::StatusCode;

use super::minio::{SignedRequest, UNRESERVED, sign};
use super::{CredentialBackend, Retry, issued_name, prefix_policy};
use crate::config::{Config, Credentials};

/// IAM's global endpoint.
pub const ENDPOINT: &str = "https://iam.amazonaws.com";
/// The region IAM's global endpoint signs requests for.
const REGION: &str = "us-east-1";
const VERSION: &str = "2010-05-08";
/// The path every App's user is created under, so the admin identity's own
/// policy can be confined to `arn:aws:iam::<account>:user/organism/*`.
const USER_PATH: &str = "/organism/";
/// The name of each App's inline policy.
const POLICY_NAME: &str = "organism-prefix";
/// IAM is eventually consistent: a new key, or its policy, can take a few
/// seconds to be honoured, so a probe is tried for up to about 30 seconds.
const PROBE: Retry = Retry {
    attempts: 10,
    interval: Duration::from_secs(3),
};

/// `prefix` on AWS: an IAM user per App, named as [`issued_name`] names it,
/// with the inline policy [`prefix_policy`] and one access key, or two
/// while a rotation runs. The secret is new at each issue and lives only in
/// memory.
pub struct Prefix {
    iam: Iam,
    config: Config,
}

impl Prefix {
    /// The backend issuing through IAM at `endpoint` as `admin`.
    pub fn new(endpoint: &str, admin: Credentials, config: Config) -> anyhow::Result<Self> {
        Ok(Self {
            iam: Iam::new(endpoint, admin)?,
            config,
        })
    }
}

#[async_trait]
impl CredentialBackend for Prefix {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let user = issued_name(&self.config, app);
        let policy = serde_json::to_string(&prefix_policy(&self.config.bucket, app))?;
        self.iam.create_user(&user).await?;
        self.iam.put_user_policy(&user, &policy).await?;
        // A user holds at most two keys; the ones issued before stop working.
        for key in self.iam.access_keys(&user).await? {
            self.iam.delete_access_key(&user, &key).await?;
        }
        self.iam.create_access_key(&user).await
    }

    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let store = crate::bucket::store(&self.config, credentials)?;
        PROBE.probe(|| super::probe(&store, app)).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let user = issued_name(&self.config, app);
        for key in self.iam.access_keys(&user).await? {
            self.iam.delete_access_key(&user, &key).await?;
        }
        self.iam.delete_user_policy(&user).await?;
        self.iam.delete_user(&user).await
    }

    /// A second access key of the App's user. A user holds at most two, so
    /// any but `current`, which a rotation cut short left, goes first.
    async fn rotate(&self, app: &str, current: &Credentials) -> anyhow::Result<Credentials> {
        let user = issued_name(&self.config, app);
        for key in self.iam.access_keys(&user).await? {
            if key != current.access_key_id {
                self.iam.delete_access_key(&user, &key).await?;
            }
        }
        self.iam.create_access_key(&user).await
    }

    /// Deletes the key only as the App's user's, so no other user's key is
    /// ever deleted.
    async fn revoke_key(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let user = issued_name(&self.config, app);
        self.iam
            .delete_access_key(&user, &credentials.access_key_id)
            .await
    }

    /// A revoked key can be as slow to take effect as a new one.
    fn revocation(&self) -> Retry {
        Retry {
            attempts: 15,
            interval: Duration::from_secs(2),
        }
    }

    fn rotates(&self) -> bool {
        true
    }

    fn store(&self) -> String {
        format!("AWS IAM at {}", self.iam.endpoint)
    }
}

/// AWS IAM's Query API, called as the admin identity.
struct Iam {
    http: reqwest::Client,
    endpoint: String,
    credentials: Credentials,
}

impl Iam {
    fn new(endpoint: &str, credentials: Credentials) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the IAM client")?;
        Ok(Self {
            http,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            credentials,
        })
    }

    /// Creates the user `user` under [`USER_PATH`]; one that exists already
    /// is kept.
    async fn create_user(&self, user: &str) -> anyhow::Result<()> {
        let created = self
            .call("CreateUser", &[("Path", USER_PATH), ("UserName", user)])
            .await;
        match created {
            Err(error) if is(&error, "EntityAlreadyExists") => Ok(()),
            result => result.map(drop),
        }
        .with_context(|| format!("create IAM user {user}"))
    }

    /// Creates or replaces `user`'s inline policy [`POLICY_NAME`].
    async fn put_user_policy(&self, user: &str, policy: &str) -> anyhow::Result<()> {
        let params = [
            ("PolicyDocument", policy),
            ("PolicyName", POLICY_NAME),
            ("UserName", user),
        ];
        self.call("PutUserPolicy", &params)
            .await
            .map(drop)
            .with_context(|| format!("put IAM user {user}'s policy {POLICY_NAME}"))
    }

    /// The ids of `user`'s access keys; none when the user doesn't exist.
    async fn access_keys(&self, user: &str) -> anyhow::Result<Vec<String>> {
        let listed = self.call("ListAccessKeys", &[("UserName", user)]).await;
        let body = match listed {
            Err(error) if is(&error, "NoSuchEntity") => return Ok(Vec::new()),
            result => result.with_context(|| format!("list IAM user {user}'s access keys"))?,
        };
        Ok(elements(&body, "AccessKeyId"))
    }

    /// Creates an access key for `user`.
    async fn create_access_key(&self, user: &str) -> anyhow::Result<Credentials> {
        let body = self
            .call("CreateAccessKey", &[("UserName", user)])
            .await
            .with_context(|| format!("create an access key for IAM user {user}"))?;
        let field = |name: &str| {
            elements(&body, name)
                .into_iter()
                .next()
                .with_context(|| format!("IAM's CreateAccessKey answer has no {name}"))
        };
        Ok(Credentials {
            access_key_id: field("AccessKeyId")?,
            secret_access_key: field("SecretAccessKey")?,
            session_token: None,
        })
    }

    /// Deletes `user`'s access key `key`; one that doesn't exist counts as
    /// deleted.
    async fn delete_access_key(&self, user: &str, key: &str) -> anyhow::Result<()> {
        let params = [("AccessKeyId", key), ("UserName", user)];
        absent_ok(self.call("DeleteAccessKey", &params).await)
            .with_context(|| format!("delete IAM user {user}'s access key {key}"))
    }

    /// Deletes `user`'s inline policy [`POLICY_NAME`]; one that doesn't
    /// exist counts as deleted.
    async fn delete_user_policy(&self, user: &str) -> anyhow::Result<()> {
        let params = [("PolicyName", POLICY_NAME), ("UserName", user)];
        absent_ok(self.call("DeleteUserPolicy", &params).await)
            .with_context(|| format!("delete IAM user {user}'s policy {POLICY_NAME}"))
    }

    /// Deletes `user`; one that doesn't exist counts as deleted.
    async fn delete_user(&self, user: &str) -> anyhow::Result<()> {
        absent_ok(self.call("DeleteUser", &[("UserName", user)]).await)
            .with_context(|| format!("delete IAM user {user}"))
    }

    /// Sends one signed `action` with `params` and answers IAM's XML.
    async fn call(&self, action: &str, params: &[(&str, &str)]) -> anyhow::Result<String> {
        let body = [("Action", action)]
            .iter()
            .chain(params)
            .chain(&[("Version", VERSION)])
            .map(|(name, value)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(name, UNRESERVED),
                    utf8_percent_encode(value, UNRESERVED)
                )
            })
            .collect::<Vec<_>>()
            .join("&")
            .into_bytes();
        let url =
            reqwest::Url::parse(&format!("{}/", self.endpoint)).context("build the IAM URL")?;
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            (None, _) => bail!("the IAM endpoint {} names no host", self.endpoint),
        };
        let signed = sign(
            &SignedRequest {
                method: "POST",
                path: "/",
                query: "",
                host: &host,
                body: &body,
                region: REGION,
                service: "iam",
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
        let first = |name: &str| elements(&text, name).into_iter().next();
        Err(IamError {
            status,
            code: first("Code").unwrap_or_default(),
            message: first("Message").unwrap_or_else(|| text.trim().to_string()),
        }
        .into())
    }
}

/// A refused IAM request: its status and IAM's error code and message.
#[derive(Debug)]
struct IamError {
    status: StatusCode,
    code: String,
    message: String,
}

impl std::fmt::Display for IamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "IAM answered {} {}: {}",
            self.status, self.code, self.message
        )
    }
}

impl std::error::Error for IamError {}

/// Whether `error` is IAM refusing with `code`.
fn is(error: &anyhow::Error, code: &str) -> bool {
    error
        .downcast_ref::<IamError>()
        .is_some_and(|error| error.code == code)
}

/// `result`, with IAM's `NoSuchEntity` made Ok.
fn absent_ok(result: anyhow::Result<String>) -> anyhow::Result<()> {
    match result {
        Err(error) if is(&error, "NoSuchEntity") => Ok(()),
        result => result.map(drop),
    }
}

/// The text of every `<name>` element in IAM's XML `body`. IAM's values
/// here (names, key ids, secrets, codes) never hold markup; a message's
/// entities stay escaped.
pub(super) fn elements(body: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    body.split(&open)
        .skip(1)
        .filter_map(|rest| rest.split_once(&close))
        .map(|(value, _)| value.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use percent_encoding::percent_decode_str;
    use serde_json::Value;

    use super::*;
    use crate::config::Config;
    use crate::storage::{CredentialBackend, prefix_policy};

    /// Whether `policy` allows `action` on `resource`, for a listing with
    /// `prefix`: an Allow statement naming the action and a resource that
    /// matches, whose `s3:prefix` condition, if any, matches too. `*` in a
    /// pattern matches any run of characters, as IAM's does.
    fn allows(policy: &Value, action: &str, resource: &str, prefix: Option<&str>) -> bool {
        let matches = |pattern: &Value, value: &str| glob(pattern.as_str().unwrap(), value);
        policy["Statement"]
            .as_array()
            .unwrap()
            .iter()
            .any(|statement| {
                statement["Effect"] == "Allow"
                    && statement["Action"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|a| a == action)
                    && statement["Resource"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|pattern| matches(pattern, resource))
                    && match statement["Condition"]["StringLike"]["s3:prefix"].as_array() {
                        None => true,
                        Some(patterns) => {
                            prefix.is_some_and(|prefix| patterns.iter().any(|p| matches(p, prefix)))
                        }
                    }
            })
    }

    fn glob(pattern: &str, value: &str) -> bool {
        match pattern.split_once('*') {
            None => pattern == value,
            Some((head, tail)) => {
                value.starts_with(head)
                    && (head.len()..=value.len())
                        .any(|at| value.is_char_boundary(at) && glob(tail, &value[at..]))
            }
        }
    }

    #[test]
    fn the_policy_reaches_only_the_apps_prefix() {
        let policy = prefix_policy("organism", "shop");
        let object = |key: &str| format!("arn:aws:s3:::organism/{key}");
        for action in [
            "s3:GetObject",
            "s3:PutObject",
            "s3:DeleteObject",
            "s3:AbortMultipartUpload",
        ] {
            assert!(allows(
                &policy,
                action,
                &object("shop/deploy/current.json"),
                None
            ));
            for outside in [
                "_organism/apps/shop.json",
                "_organism/lease.json",
                "shop_/x",
                "shopping/deploy/current.json",
                "other/deploy/current.json",
                "x",
            ] {
                assert!(
                    !allows(&policy, action, &object(outside), None),
                    "{action} {outside}"
                );
            }
        }
        let bucket = "arn:aws:s3:::organism";
        assert!(allows(&policy, "s3:ListBucket", bucket, Some("shop/")));
        assert!(allows(
            &policy,
            "s3:ListBucket",
            bucket,
            Some("shop/cells/")
        ));
        for prefix in [
            None,
            Some(""),
            Some("_organism/"),
            Some("shopping/"),
            Some("other/"),
        ] {
            assert!(
                !allows(&policy, "s3:ListBucket", bucket, prefix),
                "{prefix:?}"
            );
        }
        // Nothing else: no bucket-wide or account-wide action.
        assert!(!allows(
            &policy,
            "s3:ListMultipartUploadParts",
            &object("shop/x"),
            None
        ));
        assert!(!allows(&policy, "s3:DeleteBucket", bucket, None));
        assert!(!allows(
            &policy,
            "s3:GetObject",
            "arn:aws:s3:::other-bucket/shop/x",
            None
        ));
    }

    /// Each request's form parameters and its `authorization` header.
    type Requests = Arc<Mutex<Vec<(Vec<(String, String)>, String)>>>;

    /// A stand-in for IAM that answers each request with the next recorded
    /// response and keeps every request's form parameters and
    /// authorization.
    struct FakeIam {
        endpoint: String,
        requests: Requests,
    }

    impl FakeIam {
        async fn answering(responses: Vec<(u16, &'static str)>) -> Self {
            type Shared = (
                Requests,
                Arc<Mutex<std::vec::IntoIter<(u16, &'static str)>>>,
            );
            async fn answer(
                State((requests, responses)): State<Shared>,
                headers: HeaderMap,
                body: String,
            ) -> (StatusCode, &'static str) {
                let form = body
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .map(|(name, value)| {
                        let decode =
                            |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
                        (decode(name), decode(value))
                    })
                    .collect();
                let authorization = headers
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_string())
                    .unwrap_or_default();
                requests.lock().unwrap().push((form, authorization));
                let (status, body) = responses
                    .lock()
                    .unwrap()
                    .next()
                    .expect("a recorded response for every request");
                (StatusCode::from_u16(status).unwrap(), body)
            }
            let requests = Arc::default();
            let state: Shared = (
                Arc::clone(&requests),
                Arc::new(Mutex::new(responses.into_iter())),
            );
            let router = axum::Router::new()
                .route("/", axum::routing::post(answer))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(axum::serve(listener, router).into_future());
            Self { endpoint, requests }
        }

        fn backend(&self) -> Prefix {
            let config =
                Config::parse(r#"{ "bucket": "organism", "budget": { "memoryMb": 4096 } }"#)
                    .unwrap();
            let admin = crate::config::Credentials {
                access_key_id: "AKIAADMIN".into(),
                secret_access_key: "admin-secret".into(),
                session_token: None,
            };
            Prefix::new(&self.endpoint, admin, config).unwrap()
        }

        /// Each request's `Action`, in order.
        fn actions(&self) -> Vec<String> {
            let requests = self.requests.lock().unwrap();
            requests
                .iter()
                .map(|(form, _)| param(form, "Action"))
                .collect()
        }

        fn request(&self, index: usize) -> Vec<(String, String)> {
            self.requests.lock().unwrap()[index].0.clone()
        }
    }

    fn param(form: &[(String, String)], name: &str) -> String {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| panic!("no {name} in {form:?}"))
    }

    // Responses as IAM documents them for each action.
    const CREATE_USER: &str = r#"<CreateUserResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <CreateUserResult><User><Path>/organism/</Path><UserName>organism-x</UserName><UserId>AIDACKCEVSQ6C2EXAMPLE</UserId><Arn>arn:aws:iam::123456789012:user/organism/organism-x</Arn></User></CreateUserResult>
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</CreateUserResponse>"#;
    const PUT_USER_POLICY: &str = r#"<PutUserPolicyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</PutUserPolicyResponse>"#;
    const LIST_ONE_KEY: &str = r#"<ListAccessKeysResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <ListAccessKeysResult>
    <UserName>organism-x</UserName>
    <AccessKeyMetadata>
      <member><UserName>organism-x</UserName><AccessKeyId>AKIAOLDKEY</AccessKeyId><Status>Active</Status></member>
    </AccessKeyMetadata>
    <IsTruncated>false</IsTruncated>
  </ListAccessKeysResult>
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</ListAccessKeysResponse>"#;
    const LIST_NO_KEYS: &str = r#"<ListAccessKeysResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <ListAccessKeysResult><UserName>organism-x</UserName><AccessKeyMetadata/><IsTruncated>false</IsTruncated></ListAccessKeysResult>
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</ListAccessKeysResponse>"#;
    const DELETED: &str = r#"<DeleteAccessKeyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</DeleteAccessKeyResponse>"#;
    const CREATE_ACCESS_KEY: &str = r#"<CreateAccessKeyResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <CreateAccessKeyResult>
    <AccessKey>
      <UserName>organism-x</UserName>
      <AccessKeyId>AKIAIOSFODNN7EXAMPLE</AccessKeyId>
      <Status>Active</Status>
      <SecretAccessKey>wJalrXUtnFEMI/K7MDENG/bPxRfiCYzEXAMPLEKEY</SecretAccessKey>
    </AccessKey>
  </CreateAccessKeyResult>
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</CreateAccessKeyResponse>"#;
    const USER_EXISTS: &str = r#"<ErrorResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <Error><Type>Sender</Type><Code>EntityAlreadyExists</Code><Message>User with name organism-x already exists.</Message></Error>
  <RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId>
</ErrorResponse>"#;
    const NO_SUCH_ENTITY: &str = r#"<ErrorResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <Error><Type>Sender</Type><Code>NoSuchEntity</Code><Message>The user with name organism-x cannot be found.</Message></Error>
  <RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId>
</ErrorResponse>"#;
    const ACCESS_DENIED: &str = r#"<ErrorResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <Error><Type>Sender</Type><Code>AccessDenied</Code><Message>User: arn:aws:iam::123456789012:user/organismd is not authorized to perform: iam:CreateUser on resource: arn:aws:iam::123456789012:user/organism/organism-x</Message></Error>
  <RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId>
</ErrorResponse>"#;

    #[tokio::test]
    async fn issues_a_user_with_the_prefix_policy_and_a_fresh_key() {
        let iam = FakeIam::answering(vec![
            (200, CREATE_USER),
            (200, PUT_USER_POLICY),
            (200, LIST_ONE_KEY),
            (200, DELETED),
            (200, CREATE_ACCESS_KEY),
        ])
        .await;
        let backend = iam.backend();
        let credentials = backend.issue("shop").await.unwrap();
        assert_eq!(credentials.access_key_id, "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(
            credentials.secret_access_key,
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYzEXAMPLEKEY"
        );
        assert!(credentials.session_token.is_none());
        assert_eq!(
            iam.actions(),
            [
                "CreateUser",
                "PutUserPolicy",
                "ListAccessKeys",
                "DeleteAccessKey",
                "CreateAccessKey"
            ]
        );

        let user = param(&iam.request(0), "UserName");
        assert!(user.starts_with("organism-") && user.len() == 25, "{user}");
        assert_eq!(param(&iam.request(0), "Path"), "/organism/");
        let policy = iam.request(1);
        assert_eq!(param(&policy, "UserName"), user);
        assert_eq!(param(&policy, "PolicyName"), "organism-prefix");
        let document: Value = serde_json::from_str(&param(&policy, "PolicyDocument")).unwrap();
        assert_eq!(document, prefix_policy("organism", "shop"));
        // The key issued before stops working.
        assert_eq!(param(&iam.request(3), "AccessKeyId"), "AKIAOLDKEY");
        assert_eq!(param(&iam.request(4), "UserName"), user);
        for (form, authorization) in iam.requests.lock().unwrap().iter() {
            assert_eq!(param(form, "Version"), "2010-05-08");
            assert!(
                authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIAADMIN/")
                    && authorization.contains("/us-east-1/iam/aws4_request"),
                "{authorization}"
            );
        }
    }

    #[tokio::test]
    async fn issuing_again_reuses_the_apps_user() {
        let iam = FakeIam::answering(vec![
            (409, USER_EXISTS),
            (200, PUT_USER_POLICY),
            (200, LIST_NO_KEYS),
            (200, CREATE_ACCESS_KEY),
        ])
        .await;
        let credentials = iam.backend().issue("shop").await.unwrap();
        assert_eq!(credentials.access_key_id, "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(
            iam.actions(),
            [
                "CreateUser",
                "PutUserPolicy",
                "ListAccessKeys",
                "CreateAccessKey"
            ]
        );
    }

    #[tokio::test]
    async fn names_each_app_its_own_user() {
        let iam = FakeIam::answering(vec![
            (200, CREATE_USER),
            (200, PUT_USER_POLICY),
            (200, LIST_NO_KEYS),
            (200, CREATE_ACCESS_KEY),
            (200, CREATE_USER),
            (200, PUT_USER_POLICY),
            (200, LIST_NO_KEYS),
            (200, CREATE_ACCESS_KEY),
        ])
        .await;
        let backend = iam.backend();
        backend.issue("shop").await.unwrap();
        backend.issue("blog").await.unwrap();
        assert_ne!(
            param(&iam.request(0), "UserName"),
            param(&iam.request(4), "UserName")
        );
    }

    #[tokio::test]
    async fn revokes_the_keys_the_policy_and_the_user() {
        let iam = FakeIam::answering(vec![
            (200, LIST_ONE_KEY),
            (200, DELETED),
            (200, DELETED),
            (200, DELETED),
        ])
        .await;
        iam.backend().revoke("shop").await.unwrap();
        assert_eq!(
            iam.actions(),
            [
                "ListAccessKeys",
                "DeleteAccessKey",
                "DeleteUserPolicy",
                "DeleteUser"
            ]
        );
        assert_eq!(param(&iam.request(1), "AccessKeyId"), "AKIAOLDKEY");
        assert_eq!(param(&iam.request(2), "PolicyName"), "organism-prefix");
    }

    #[tokio::test]
    async fn revoking_what_was_never_issued_succeeds() {
        let iam = FakeIam::answering(vec![
            (404, NO_SUCH_ENTITY),
            (404, NO_SUCH_ENTITY),
            (404, NO_SUCH_ENTITY),
        ])
        .await;
        iam.backend().revoke("shop").await.unwrap();
        assert_eq!(
            iam.actions(),
            ["ListAccessKeys", "DeleteUserPolicy", "DeleteUser"]
        );
    }

    const LIST_TWO_KEYS: &str = r#"<ListAccessKeysResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
  <ListAccessKeysResult>
    <UserName>organism-x</UserName>
    <AccessKeyMetadata>
      <member><UserName>organism-x</UserName><AccessKeyId>AKIAOLDKEY</AccessKeyId><Status>Active</Status></member>
      <member><UserName>organism-x</UserName><AccessKeyId>AKIASTRAYKEY</AccessKeyId><Status>Active</Status></member>
    </AccessKeyMetadata>
    <IsTruncated>false</IsTruncated>
  </ListAccessKeysResult>
  <ResponseMetadata><RequestId>7a62c49f-347e-4fc4-9331-6e8eEXAMPLE</RequestId></ResponseMetadata>
</ListAccessKeysResponse>"#;

    fn old_key() -> Credentials {
        Credentials {
            access_key_id: "AKIAOLDKEY".into(),
            secret_access_key: "old-secret".into(),
            session_token: None,
        }
    }

    #[tokio::test]
    async fn rotates_onto_a_second_key_of_the_apps_user() {
        let iam = FakeIam::answering(vec![
            // rotate: a stray key left by an earlier rotation goes, the
            // current one stays, and a second is created.
            (200, LIST_TWO_KEYS),
            (200, DELETED),
            (200, CREATE_ACCESS_KEY),
            // revoke_key: only the old key.
            (200, DELETED),
        ])
        .await;
        let backend = iam.backend();
        assert!(backend.rotates());
        let new = backend.rotate("shop", &old_key()).await.unwrap();
        assert_eq!(new.access_key_id, "AKIAIOSFODNN7EXAMPLE");
        backend.revoke_key("shop", &old_key()).await.unwrap();
        assert_eq!(
            iam.actions(),
            [
                "ListAccessKeys",
                "DeleteAccessKey",
                "CreateAccessKey",
                "DeleteAccessKey"
            ]
        );
        let user = param(&iam.request(0), "UserName");
        assert_eq!(param(&iam.request(1), "AccessKeyId"), "AKIASTRAYKEY");
        assert_eq!(param(&iam.request(2), "UserName"), user);
        assert_eq!(param(&iam.request(3), "AccessKeyId"), "AKIAOLDKEY");
        assert_eq!(param(&iam.request(3), "UserName"), user);
    }

    #[tokio::test]
    async fn revoking_a_key_already_gone_succeeds() {
        let iam = FakeIam::answering(vec![(404, NO_SUCH_ENTITY)]).await;
        iam.backend().revoke_key("shop", &old_key()).await.unwrap();
        assert_eq!(iam.actions(), ["DeleteAccessKey"]);
    }

    #[tokio::test]
    async fn a_refused_call_reports_iams_error() {
        let iam = FakeIam::answering(vec![(403, ACCESS_DENIED)]).await;
        let error = iam.backend().issue("shop").await.err().unwrap();
        let error = format!("{error:#}");
        assert!(
            error.contains("AccessDenied")
                && error.contains("not authorized to perform: iam:CreateUser"),
            "{error}"
        );
    }
}
