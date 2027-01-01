//! A fake of the Cloudflare API that `bucketPerApp` issues each App's bucket
//! and token through, backed by the disposable SeaweedFS test store.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::store;

#[derive(Default)]
struct Account {
    buckets: Vec<String>,
    /// Each token's name by its id.
    tokens: BTreeMap<String, String>,
    created: usize,
}

type Shared = State<Arc<Mutex<Account>>>;

/// Cloudflare's R2 bucket and account token routes for the account `acct`,
/// on a loopback port. A token is a SeaweedFS user that reaches only the
/// bucket its policy names, with the S3 credentials R2 derives from a token:
/// its id, and the SHA-256 of its value.
pub struct FakeCloudflare {
    pub url: String,
    account: Arc<Mutex<Account>>,
}

impl FakeCloudflare {
    pub fn start() -> Self {
        let account = Arc::new(Mutex::new(Account::default()));
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the fake Cloudflare API");
        listener.set_nonblocking(true).unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/accounts/acct/r2/buckets", post(create_bucket))
            .route("/accounts/acct/r2/buckets/{name}", delete(delete_bucket))
            .route("/accounts/acct/tokens", get(tokens).post(create_token))
            .route("/accounts/acct/tokens/{id}", delete(delete_token))
            .with_state(account.clone());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, router).await.unwrap();
            });
        });
        Self {
            url: format!("http://{address}"),
            account,
        }
    }

    /// The account's buckets, oldest first.
    pub fn buckets(&self) -> Vec<String> {
        self.account.lock().unwrap().buckets.clone()
    }
}

fn ok(result: Value) -> Response {
    axum::Json(json!({ "success": true, "result": result })).into_response()
}

async fn create_bucket(State(account): Shared, axum::Json(body): axum::Json<Value>) -> Response {
    let name = body["name"].as_str().unwrap().to_string();
    let mut account = account.lock().unwrap();
    if account.buckets.contains(&name) {
        return (StatusCode::CONFLICT, "the bucket already exists").into_response();
    }
    store::create_bucket(&name);
    account.buckets.push(name);
    ok(json!({}))
}

async fn delete_bucket(State(account): Shared, UrlPath(name): UrlPath<String>) -> Response {
    let mut account = account.lock().unwrap();
    if !account.buckets.contains(&name) {
        return (StatusCode::NOT_FOUND, "no such bucket").into_response();
    }
    store::remove_bucket(&name);
    account.buckets.retain(|bucket| *bucket != name);
    ok(json!({}))
}

async fn tokens(State(account): Shared) -> Response {
    let account = account.lock().unwrap();
    let tokens = (account.tokens.iter()).map(|(id, name)| json!({ "id": id, "name": name }));
    ok(tokens.collect())
}

async fn create_token(State(account): Shared, axum::Json(body): axum::Json<Value>) -> Response {
    let name = body["name"].as_str().unwrap().to_string();
    let resources = body["policies"][0]["resources"].as_object().unwrap();
    let bucket = (resources.keys().next().unwrap())
        .strip_prefix("com.cloudflare.edge.r2.bucket.acct_default_")
        .expect("the token names a bucket of the account");
    let mut account = account.lock().unwrap();
    account.created += 1;
    // Unique among the tests sharing the store, as the bucket is.
    let id = sha256(&format!("{bucket} {}", account.created))[..32].to_string();
    let value = format!("value of {id}");
    store::create_user(&id, &sha256(&value), bucket);
    account.tokens.insert(id.clone(), name);
    ok(json!({ "id": id, "value": value }))
}

async fn delete_token(State(account): Shared, UrlPath(id): UrlPath<String>) -> Response {
    let mut account = account.lock().unwrap();
    if account.tokens.remove(&id).is_none() {
        return (StatusCode::NOT_FOUND, "no such token").into_response();
    }
    store::delete_user(&id);
    ok(json!({ "id": id }))
}

fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
