//! `bucketPerApp` on Cloudflare R2: each App gets a bucket of its own and an
//! account-owned API token whose only permission is "Workers R2 Storage
//! Bucket Item Write" on that bucket, created and removed through
//! Cloudflare's API. R2 derives a token's S3 credentials from it: the
//! access key id is the token's id, and the secret is the SHA-256 of its
//! value (developers.cloudflare.com/r2/api/tokens/).

use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{CredentialBackend, Retry, issued_name, probe_inside, probe_outside};
use crate::config::{Config, Credentials};
use crate::token;

/// Cloudflare's API.
pub const API: &str = "https://api.cloudflare.com/client/v4";

/// A new token can take a moment to reach R2, so the probe of the App's
/// bucket is tried for up to ten seconds.
const PROBE: Retry = Retry {
    attempts: 11,
    interval: Duration::from_secs(1),
};

/// `bucketPerApp` on R2: a bucket per App, holding the App's Prefix, and
/// Cloudflare API tokens allowed only that bucket's objects, all named by
/// [`issued_name`]. R2 tokens can't be confined to a prefix, so this is how
/// R2 isolates Apps. A rotation creates a second token of that name beside
/// the first.
pub struct Buckets {
    api: Api,
    config: Config,
}

impl Buckets {
    pub fn new(api: Api, config: Config) -> Self {
        Self { api, config }
    }

    /// organismd's config, but naming App `app`'s bucket.
    fn app_config(&self, app: &str) -> Config {
        Config {
            bucket: issued_name(&self.config, app),
            ..self.config.clone()
        }
    }
}

#[async_trait]
impl CredentialBackend for Buckets {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let name = issued_name(&self.config, app);
        self.api.create_bucket(&name).await?;
        self.revoke(app).await?;
        self.api.create_token(&name, &name).await
    }

    /// Inside the App's bucket the credentials must reach its Prefix; in
    /// organismd's bucket they must reach nothing.
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let own = crate::bucket::store(&self.app_config(app), credentials)?;
        PROBE.probe(|| probe_inside(&own, app)).await?;
        let organism = crate::bucket::store(&self.config, credentials)?;
        probe_outside(&organism, app).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let name = issued_name(&self.config, app);
        for id in self.api.tokens_named(&name).await? {
            self.api.delete_token(&id).await?;
        }
        Ok(())
    }

    async fn rotate(&self, app: &str, _current: &Credentials) -> anyhow::Result<Credentials> {
        let name = issued_name(&self.config, app);
        self.api.create_token(&name, &name).await
    }

    /// Deletes the token whose id is `credentials`' access key id, only
    /// when it is one of the App's, so no other token of the account is
    /// ever deleted.
    async fn revoke_key(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let name = issued_name(&self.config, app);
        let id = &credentials.access_key_id;
        if !self.api.tokens_named(&name).await?.contains(id) {
            return Ok(());
        }
        self.api.delete_token(id).await
    }

    /// A revoked token can be as slow to take effect as a new one.
    fn revocation(&self) -> Retry {
        PROBE
    }

    fn rotates(&self) -> bool {
        true
    }

    fn store(&self) -> String {
        format!("Cloudflare R2 in account {}", self.api.account)
    }

    fn bucket(&self, app: &str) -> Option<String> {
        Some(issued_name(&self.config, app))
    }

    async fn remove_bucket(&self, app: &str) -> anyhow::Result<()> {
        self.api
            .delete_bucket(&issued_name(&self.config, app))
            .await
    }
}

/// "Workers R2 Storage Bucket Item Write": read, write and list objects in
/// the buckets a policy names, and nothing else (its id, as Cloudflare's
/// R2 Data Catalog docs publish it; the name is cosmetic).
const BUCKET_ITEM_WRITE: &str = "2efd5506f9c8494dacb1fa10a3e7d5b6";

/// Cloudflare's API for one account, called with an API token holding
/// "Workers R2 Storage Write" and "Account API Tokens Write".
pub struct Api {
    http: reqwest::Client,
    base: String,
    account: String,
    token: String,
}

impl Api {
    pub fn new(base: &str, account: &str, token: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the Cloudflare API client")?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            account: account.to_string(),
            token: token.to_string(),
        })
    }

    /// Creates the bucket `name` in the default jurisdiction; one this
    /// account already owns counts as created.
    pub async fn create_bucket(&self, name: &str) -> anyhow::Result<()> {
        let created = self
            .call(Method::POST, "r2/buckets", Some(json!({ "name": name })))
            .await;
        match created {
            Err(error) if status(&error) == Some(StatusCode::CONFLICT) => Ok(()),
            created => created.map(drop),
        }
        .with_context(|| format!("create R2 bucket {name}"))
    }

    /// Deletes the bucket `name`, which must be empty; one that doesn't
    /// exist counts as deleted.
    pub async fn delete_bucket(&self, name: &str) -> anyhow::Result<()> {
        let deleted = self
            .call(Method::DELETE, &format!("r2/buckets/{name}"), None)
            .await;
        absent_ok(deleted).with_context(|| format!("delete R2 bucket {name}"))
    }

    /// Creates the token `name`, allowed only to read, write and list the
    /// objects of `bucket`, and returns its S3 credentials.
    pub async fn create_token(&self, name: &str, bucket: &str) -> anyhow::Result<Credentials> {
        let resource = format!(
            "com.cloudflare.edge.r2.bucket.{}_default_{bucket}",
            self.account
        );
        let body = json!({
            "name": name,
            "policies": [{
                "effect": "allow",
                "resources": { resource: "*" },
                "permission_groups": [{ "id": BUCKET_ITEM_WRITE }],
            }],
        });
        let created = (self.call(Method::POST, "tokens", Some(body)).await)
            .with_context(|| format!("create Cloudflare API token {name}"))?;
        let (Some(id), Some(value)) = (
            created["result"]["id"].as_str(),
            created["result"]["value"].as_str(),
        ) else {
            anyhow::bail!("Cloudflare created API token {name} but returned no id and value");
        };
        Ok(Credentials {
            access_key_id: id.to_string(),
            secret_access_key: token::hex(&Sha256::digest(value.as_bytes())),
            session_token: None,
        })
    }

    /// The ids of every token of this account named `name`.
    pub async fn tokens_named(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let mut ids = Vec::new();
        for page in 1.. {
            let listed = (self
                .call(
                    Method::GET,
                    &format!("tokens?page={page}&per_page=50"),
                    None,
                )
                .await)
                .context("list Cloudflare API tokens")?;
            let tokens = listed["result"].as_array().cloned().unwrap_or_default();
            ids.extend(
                tokens
                    .iter()
                    .filter(|token| token["name"] == name)
                    .filter_map(|token| token["id"].as_str().map(str::to_string)),
            );
            let pages = listed["result_info"]["total_pages"].as_u64().unwrap_or(1);
            if tokens.is_empty() || page >= pages {
                break;
            }
        }
        Ok(ids)
    }

    /// Deletes the token `id`; one that doesn't exist counts as deleted.
    pub async fn delete_token(&self, id: &str) -> anyhow::Result<()> {
        let deleted = self
            .call(Method::DELETE, &format!("tokens/{id}"), None)
            .await;
        absent_ok(deleted).with_context(|| format!("delete Cloudflare API token {id}"))
    }

    /// Sends one request under `/accounts/<account>/` and returns its JSON.
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
        let url = format!("{}/accounts/{}/{path}", self.base, self.account);
        let mut request = self.http.request(method, url).bearer_auth(&self.token);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(serde_json::to_vec(&body)?);
        }
        let response = request.send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ApiError { status, text }.into());
        }
        // Never the answer itself: a created token's carries its value.
        serde_json::from_str(&text).with_context(|| format!("read Cloudflare's {status} answer"))
    }
}

/// A refused request: Cloudflare's status and its JSON errors.
#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    text: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Cloudflare answered {}: {}",
            self.status,
            self.text.trim()
        )
    }
}

impl std::error::Error for ApiError {}

fn status(error: &anyhow::Error) -> Option<StatusCode> {
    error.downcast_ref::<ApiError>().map(|error| error.status)
}

/// `result`, with a 404 for a bucket or token that doesn't exist made Ok.
fn absent_ok(result: anyhow::Result<Value>) -> anyhow::Result<()> {
    match result {
        Err(error) if status(&error) == Some(StatusCode::NOT_FOUND) => Ok(()),
        result => result.map(drop),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, Uri};

    use super::*;

    /// One request as Cloudflare received it.
    #[derive(Debug)]
    pub(in crate::storage) struct Received {
        pub request: String,
        pub authorization: String,
        pub body: Value,
    }

    #[derive(Clone)]
    struct Recorder {
        received: Arc<Mutex<Vec<Received>>>,
        /// Answers, in order, as recorded from Cloudflare's API reference.
        answers: Arc<Mutex<Vec<(u16, Value)>>>,
    }

    async fn answer(
        State(recorder): State<Recorder>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> (axum::http::StatusCode, String) {
        recorder.received.lock().unwrap().push(Received {
            request: format!("{method} {uri}"),
            authorization: headers["authorization"].to_str().unwrap().to_string(),
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        });
        let (status, body) = recorder.answers.lock().unwrap().remove(0);
        (
            axum::http::StatusCode::from_u16(status).unwrap(),
            body.to_string(),
        )
    }

    /// A Cloudflare API that answers `answers` in order, and the requests
    /// it received.
    pub(in crate::storage) async fn cloudflare(
        answers: Vec<(u16, Value)>,
    ) -> (Api, Arc<Mutex<Vec<Received>>>) {
        let recorder = Recorder {
            received: Arc::default(),
            answers: Arc::new(Mutex::new(answers)),
        };
        let received = recorder.received.clone();
        let router = axum::Router::new().fallback(answer).with_state(recorder);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        let api = Api::new(&format!("http://{address}/client/v4/"), "acct", "api-token").unwrap();
        (api, received)
    }

    pub(in crate::storage) fn ok(result: Value) -> (u16, Value) {
        (
            200,
            json!({ "success": true, "errors": [], "messages": [], "result": result }),
        )
    }

    pub(in crate::storage) fn failed(status: u16, code: u64, message: &str) -> (u16, Value) {
        (
            status,
            json!({ "success": false, "errors": [{ "code": code, "message": message }], "messages": [], "result": null }),
        )
    }

    #[tokio::test]
    async fn creates_a_token_that_reaches_only_its_bucket() {
        let (api, received) = cloudflare(vec![ok(json!({
            "id": "0b4c5f1a2d3e4f5a6b7c8d9e0f1a2b3c",
            "name": "organism-0123456789abcdef",
            "status": "active",
            "value": "cf-token-value",
        }))])
        .await;
        let credentials = api
            .create_token("organism-0123456789abcdef", "organism-0123456789abcdef")
            .await
            .unwrap();
        // R2's S3 credentials: the token's id, and the SHA-256 of its value
        // (`printf cf-token-value | shasum -a 256`).
        assert_eq!(
            credentials.access_key_id,
            "0b4c5f1a2d3e4f5a6b7c8d9e0f1a2b3c"
        );
        assert_eq!(
            credentials.secret_access_key,
            "ea18fb75a99ff16fb3fd54b6bf9983daa6fa7b53e13720f2248b5b71c5bbcd55"
        );
        let received = received.lock().unwrap();
        assert_eq!(received[0].request, "POST /client/v4/accounts/acct/tokens");
        assert_eq!(received[0].authorization, "Bearer api-token");
        assert_eq!(
            received[0].body,
            json!({
                "name": "organism-0123456789abcdef",
                "policies": [{
                    "effect": "allow",
                    "resources": {
                        "com.cloudflare.edge.r2.bucket.acct_default_organism-0123456789abcdef": "*",
                    },
                    "permission_groups": [{ "id": "2efd5506f9c8494dacb1fa10a3e7d5b6" }],
                }],
            })
        );
    }

    #[tokio::test]
    async fn creates_a_bucket_once() {
        let (api, received) = cloudflare(vec![
            ok(json!({ "name": "organism-0123456789abcdef", "jurisdiction": "default", "location": "wnam", "storage_class": "Standard", "creation_date": "2026-10-12T00:00:00Z" })),
            failed(409, 10004, "The bucket you tried to create already exists, and you own it."),
        ])
        .await;
        api.create_bucket("organism-0123456789abcdef")
            .await
            .unwrap();
        api.create_bucket("organism-0123456789abcdef")
            .await
            .unwrap();
        let received = received.lock().unwrap();
        assert_eq!(
            received[0].request,
            "POST /client/v4/accounts/acct/r2/buckets"
        );
        assert_eq!(
            received[0].body,
            json!({ "name": "organism-0123456789abcdef" })
        );
    }

    #[tokio::test]
    async fn deletes_a_bucket_that_may_be_gone_already() {
        let (api, received) = cloudflare(vec![
            ok(json!({})),
            failed(404, 10006, "The specified bucket does not exist."),
            failed(409, 10008, "The bucket you tried to delete is not empty."),
        ])
        .await;
        api.delete_bucket("organism-0123456789abcdef")
            .await
            .unwrap();
        api.delete_bucket("organism-0123456789abcdef")
            .await
            .unwrap();
        let error = api
            .delete_bucket("organism-0123456789abcdef")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("is not empty"), "{error:#}");
        assert_eq!(
            received.lock().unwrap()[0].request,
            "DELETE /client/v4/accounts/acct/r2/buckets/organism-0123456789abcdef"
        );
    }

    #[tokio::test]
    async fn finds_and_deletes_tokens_by_name_on_every_page() {
        let token = |id: &str, name: &str| json!({ "id": id, "name": name, "status": "active" });
        let page = |tokens: Value, page: u64| {
            (
                200,
                json!({ "success": true, "errors": [], "messages": [], "result": tokens, "result_info": { "page": page, "per_page": 50, "total_pages": 2, "count": 2, "total_count": 3 } }),
            )
        };
        let (api, received) = cloudflare(vec![
            page(
                json!([
                    token("a1", "organism-0123456789abcdef"),
                    token("b2", "deploy")
                ]),
                1,
            ),
            page(json!([token("c3", "organism-0123456789abcdef")]), 2),
            ok(json!({ "id": "a1" })),
            failed(404, 1003, "Token not found"),
        ])
        .await;
        let ids = api.tokens_named("organism-0123456789abcdef").await.unwrap();
        assert_eq!(ids, ["a1", "c3"]);
        api.delete_token("a1").await.unwrap();
        api.delete_token("c3").await.unwrap();
        let requests: Vec<_> = (received.lock().unwrap().iter())
            .map(|received| received.request.clone())
            .collect();
        assert_eq!(
            requests,
            [
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "GET /client/v4/accounts/acct/tokens?page=2&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/a1",
                "DELETE /client/v4/accounts/acct/tokens/c3",
            ]
        );
    }

    fn r2_config() -> Config {
        Config::parse(
            r#"{
                "bucket": "organism",
                "endpoint": "https://acct.r2.cloudflarestorage.com",
                "region": "auto",
                "budget": { "memoryMb": 4096 },
            }"#,
        )
        .unwrap()
    }

    /// A token list answer holding the token `id` named `name`, and
    /// another.
    fn listed(id: &str, name: &str) -> (u16, Value) {
        (
            200,
            json!({ "success": true, "errors": [], "messages": [], "result": [{ "id": id, "name": name }, { "id": "other", "name": "deploy" }], "result_info": { "page": 1, "per_page": 50, "total_pages": 1 } }),
        )
    }

    #[tokio::test]
    async fn bucket_per_app_issues_a_bucket_and_a_token_reaching_only_it() {
        let config = r2_config();
        let name = issued_name(&config, "shop");
        let (api, received) = cloudflare(vec![
            // issue: the bucket, the earlier token gone, a new one.
            failed(
                409,
                10004,
                "The bucket you tried to create already exists, and you own it.",
            ),
            listed("old", &name),
            ok(json!({ "id": "old" })),
            ok(json!({ "id": "new", "name": name, "value": "cf-token-value" })),
            // revoke: every token of that name.
            listed("new", &name),
            ok(json!({ "id": "new" })),
            // remove_bucket.
            ok(json!({})),
        ])
        .await;
        let backend = Buckets::new(api, config);

        assert_eq!(backend.bucket("shop").as_deref(), Some(name.as_str()));
        assert_ne!(backend.bucket("shop"), backend.bucket("shop-2"));
        let credentials = backend.issue("shop").await.unwrap();
        assert_eq!(credentials.access_key_id, "new");
        backend.revoke("shop").await.unwrap();
        backend.remove_bucket("shop").await.unwrap();

        let received = received.lock().unwrap();
        let requests: Vec<_> = received.iter().map(|r| r.request.as_str()).collect();
        assert_eq!(
            requests,
            [
                "POST /client/v4/accounts/acct/r2/buckets",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/old",
                "POST /client/v4/accounts/acct/tokens",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/new",
                &format!("DELETE /client/v4/accounts/acct/r2/buckets/{name}"),
            ]
        );
        assert_eq!(received[0].body, json!({ "name": name }));
        let resource = format!("com.cloudflare.edge.r2.bucket.acct_default_{name}");
        assert_eq!(received[3].body["name"], json!(name));
        assert_eq!(
            received[3].body["policies"][0]["resources"],
            json!({ resource: "*" })
        );
    }

    #[tokio::test]
    async fn bucket_per_app_rotates_onto_a_second_token_and_revokes_only_the_old() {
        let config = r2_config();
        let name = issued_name(&config, "shop");
        let (api, received) = cloudflare(vec![
            // rotate: a second token of the App's name, the first kept.
            ok(json!({ "id": "second", "name": name, "value": "cf-second-value" })),
            // revoke_key: the old token, found among the App's.
            listed("first", &name),
            ok(json!({ "id": "first" })),
            // revoke_key of a token that isn't the App's deletes nothing.
            listed("second", &name),
        ])
        .await;
        let backend = Buckets::new(api, config);
        assert!(backend.rotates());
        let first = Credentials {
            access_key_id: "first".into(),
            secret_access_key: "first-secret".into(),
            session_token: None,
        };
        let second = backend.rotate("shop", &first).await.unwrap();
        assert_eq!(second.access_key_id, "second");
        backend.revoke_key("shop", &first).await.unwrap();
        let foreign = Credentials {
            access_key_id: "other".into(),
            ..first
        };
        backend.revoke_key("shop", &foreign).await.unwrap();

        let received = received.lock().unwrap();
        let requests: Vec<_> = received.iter().map(|r| r.request.as_str()).collect();
        assert_eq!(
            requests,
            [
                "POST /client/v4/accounts/acct/tokens",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/first",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
            ]
        );
        assert_eq!(received[0].body["name"], json!(name));
    }

    #[tokio::test]
    async fn an_unreadable_answer_never_carries_its_body_into_the_error() {
        // A created token's answer, cut short.
        let router = axum::Router::new().fallback(|| async {
            r#"{"success":true,"result":{"id":"t","value":"cf-token-value""#
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        let api = Api::new(&format!("http://{address}/client/v4/"), "acct", "api-token").unwrap();
        let error = api.create_token("t", "b").await.err().unwrap();
        let error = format!("{error:#}");
        assert!(!error.contains("cf-token-value"), "{error}");
        assert!(error.contains("200 OK"), "{error}");
    }

    #[tokio::test]
    async fn reports_what_cloudflare_refused() {
        let (api, _) = cloudflare(vec![failed(
            403,
            9109,
            "Unauthorized to access requested resource",
        )])
        .await;
        // Credentials have no Debug, so their secret never reaches a log.
        let error = (api.create_token("organism-0123456789abcdef", "b").await)
            .err()
            .expect("a refused token is an error");
        let error = format!("{error:#}");
        assert!(
            error.contains("create Cloudflare API token organism-0123456789abcdef")
                && error.contains("403")
                && error.contains("Unauthorized to access requested resource"),
            "{error}"
        );
    }
}
