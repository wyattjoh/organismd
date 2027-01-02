//! A fake of the Cloudflare API routes that `organismctl cloudflare export` calls, and of the
//! copier Worker it uploads, each on a loopback port of its own. The Worker is apart, so that
//! one served by a real workerd from the uploaded modules can take its place.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State as Shared;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use ring::hmac;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// One request either side got.
#[derive(Clone, Debug)]
pub struct Seen {
    /// Whether the Worker got it, and not the API.
    pub worker: bool,
    pub method: String,
    /// With its query.
    pub path: String,
    pub headers: String,
    pub body: String,
}

impl Seen {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// How the copier Worker treats an `export`.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Copies {
    #[default]
    Whole,
    /// Ends with an error line.
    Fails,
    /// The answer ends in the middle.
    Drops,
    /// No answer comes.
    Hangs,
    /// Somebody else deploys while it copies.
    Meanwhile,
    /// A version made from the copier's, as a changed secret would, is deployed while it copies.
    Derived,
}

/// What happens to an upload.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Uploads {
    #[default]
    Answered,
    /// The version is made, and no answer comes.
    Silent,
    /// Somebody else deploys while it is made.
    Meanwhile,
}

pub struct Cloudflare {
    /// Each version by its ID: as set up, or as uploaded.
    pub versions: BTreeMap<String, Value>,
    /// Newest first, so the first is live. Each is versions and their percentages.
    pub deployments: Vec<Vec<(String, f64)>>,
    pub namespaces: Vec<Value>,
    /// The Cloudflare IDs of the class's objects that hold data.
    pub stored: Vec<String>,
    /// The alarm of each object that holds data, by its name.
    pub objects: BTreeMap<String, i64>,
    pub seen: Vec<Seen>,
    pub copies: Copies,
    pub uploads: Uploads,
    /// How long after it came the first deployment takes effect, and it is never answered.
    pub silent_swap: Option<Duration>,
    /// Whether deploying the recorded versions again fails.
    pub restore_fails: bool,
    pub delete_fails: bool,
    deploys: usize,
}

type State = Shared<Arc<Mutex<Cloudflare>>>;

pub struct FakeCloudflareWorkers {
    /// For `ORGANISM_TEST_CLOUDFLARE_API`.
    pub api: String,
    /// For `--url`.
    pub worker: String,
    cloudflare: Arc<Mutex<Cloudflare>>,
}

/// The fake's `idFromName`.
pub fn cloudflare_id(name: &str) -> String {
    hex(&Sha256::digest(name))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl FakeCloudflareWorkers {
    /// A Worker `shop` with the SQLite classes `Room` and `Lobby`, whose version `v1` is live.
    pub fn start() -> Self {
        let version = json!({
            "compatibility_date": "2024-01-01",
            "compatibility_flags": ["nodejs_compat"],
            "bindings": [
                { "type": "secret_text", "name": "API_KEY" },
                { "type": "plain_text", "name": "MODE", "text": "on" },
                { "type": "json", "name": "CONFIG", "json": {} },
                { "type": "kv_namespace", "name": "CACHE", "namespace_id": "kv" },
                { "type": "workflow", "name": "FLOW", "workflow_name": "flow", "class_name": "Flow" },
            ],
        });
        let namespace = |id: &str, class: &str| json!({ "id": id, "script": "shop", "class": class, "use_sqlite": true });
        let cloudflare = Arc::new(Mutex::new(Cloudflare {
            versions: BTreeMap::from([("v1".into(), version)]),
            deployments: vec![vec![("v1".into(), 100.0)]],
            namespaces: vec![namespace("ns-room", "Room"), namespace("ns-lobby", "Lobby")],
            stored: Vec::new(),
            objects: BTreeMap::new(),
            seen: Vec::new(),
            copies: Copies::Whole,
            uploads: Uploads::Answered,
            silent_swap: None,
            restore_fails: false,
            delete_fails: false,
            deploys: 0,
        }));
        Self {
            api: serve(Router::new().fallback(api).with_state(cloudflare.clone())),
            worker: serve(
                Router::new()
                    .fallback(worker)
                    .with_state(cloudflare.clone()),
            ),
            cloudflare,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, Cloudflare> {
        self.cloudflare.lock().unwrap()
    }

    /// An object that holds data, which the API lists too.
    pub fn object(&self, name: &str, alarm: i64) {
        let mut state = self.state();
        state.objects.insert(name.into(), alarm);
        state.stored.push(cloudflare_id(name));
    }
}

fn serve(router: Router) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a fake");
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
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
    url
}

fn record(
    state: &mut Cloudflare,
    worker: bool,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &Bytes,
) {
    state.seen.push(Seen {
        worker,
        method: method.to_string(),
        path: uri.to_string(),
        headers: format!("{headers:?}"),
        body: String::from_utf8_lossy(body).into_owned(),
    });
}

fn ok(result: Value) -> Response {
    axum::Json(json!({ "success": true, "errors": [], "result": result })).into_response()
}

fn no(status: StatusCode, message: &str) -> Response {
    let body = json!({ "success": false, "errors": [{ "code": 10007, "message": message }] });
    (status, axum::Json(body)).into_response()
}

async fn api(
    Shared(cloudflare): State,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let mut delay = None;
    let mut silent = false;
    let answer = {
        let mut state = cloudflare.lock().unwrap();
        record(&mut state, false, &method, &uri, &headers, &body);
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        match (method.as_str(), parts.as_slice()) {
            (
                "GET",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "scripts",
                    "shop",
                    "deployments",
                ],
            ) => {
                let deployments = state.deployments.iter().map(|versions| {
                    let versions = versions.iter().map(
                        |(id, percentage)| json!({ "version_id": id, "percentage": percentage }),
                    );
                    json!({ "strategy": "percentage", "versions": versions.collect::<Vec<_>>() })
                });
                ok(json!({ "deployments": deployments.collect::<Vec<_>>() }))
            }
            (
                "POST",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "scripts",
                    "shop",
                    "deployments",
                ],
            ) => {
                let versions: Vec<(String, f64)> = (body["versions"].as_array().unwrap().iter())
                    .map(|version| {
                        let id = version["version_id"].as_str().unwrap().into();
                        (id, version["percentage"].as_f64().unwrap())
                    })
                    .collect();
                state.deploys += 1;
                match state.silent_swap {
                    Some(after) if state.deploys == 1 => {
                        delay = Some((after, versions));
                        ok(json!({}))
                    }
                    _ if state.restore_fails && state.deploys > 1 => {
                        no(StatusCode::INTERNAL_SERVER_ERROR, "try again")
                    }
                    _ => {
                        state.deployments.insert(0, versions);
                        ok(json!({}))
                    }
                }
            }
            (
                "GET",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "workers",
                    "shop",
                    "versions",
                    id,
                ],
            ) => match state.versions.get(*id) {
                Some(version) => ok(version.clone()),
                None => no(StatusCode::NOT_FOUND, "no such version"),
            },
            ("POST", ["accounts", "acct", "workers", "workers", "shop", "versions"]) => {
                let id = format!("copier-{}", state.versions.len());
                state.versions.insert(id.clone(), body);
                if state.uploads == Uploads::Meanwhile {
                    state.deployments.insert(0, vec![("v9".into(), 100.0)]);
                }
                silent = state.uploads == Uploads::Silent;
                ok(json!({ "id": id }))
            }
            (
                "DELETE",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "workers",
                    "shop",
                    "versions",
                    id,
                ],
            ) => {
                if state.delete_fails {
                    no(StatusCode::BAD_REQUEST, "the version is in use")
                } else {
                    state.versions.remove(*id);
                    ok(json!({}))
                }
            }
            (
                "GET",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "durable_objects",
                    "namespaces",
                ],
            ) => ok(state.namespaces.clone().into()),
            (
                "GET",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "durable_objects",
                    "namespaces",
                    _,
                    "objects",
                ],
            ) => {
                // Two at a time, so that the cursor is followed.
                let from: usize = (uri.query().unwrap_or_default().split('&'))
                    .find_map(|pair| pair.strip_prefix("cursor="))
                    .map_or(0, |cursor| cursor.parse().unwrap());
                let page: Vec<Value> = (state.stored.iter().skip(from).take(2))
                    .map(|id| json!({ "id": id, "hasStoredData": true }))
                    .collect();
                let next = (from + 2 < state.stored.len()).then(|| (from + 2).to_string());
                axum::Json(json!({
                    "success": true,
                    "result": page,
                    "result_info": { "cursor": next.unwrap_or_default() },
                }))
                .into_response()
            }
            (
                "GET",
                [
                    "accounts",
                    "acct",
                    "workers",
                    "scripts",
                    "shop",
                    "subdomain",
                ],
            ) => ok(json!({ "enabled": false })),
            _ => no(StatusCode::NOT_FOUND, "no such Worker"),
        }
    };
    if let Some((after, versions)) = delay {
        let cloudflare = cloudflare.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            cloudflare.lock().unwrap().deployments.insert(0, versions);
        });
        silent = true;
    }
    if silent {
        std::future::pending::<()>().await;
    }
    answer
}

async fn worker(
    Shared(cloudflare): State,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (run, answer): (String, Option<Response>) = {
        let mut state = cloudflare.lock().unwrap();
        record(&mut state, true, &method, &uri, &headers, &body);
        let live = state.deployments[0][0].0.clone();
        let bindings = state
            .versions
            .get(&live)
            .map(|version| version["bindings"].clone());
        let text = |name: &str| {
            let bindings = bindings.as_ref()?.as_array()?;
            let binding = bindings.iter().find(|binding| binding["name"] == name)?;
            Some(binding["text"].as_str()?.to_string())
        };
        let (Some(run), Some(secret)) = (text("ORGANISM_RUN"), text("ORGANISM_SECRET")) else {
            return "the App".into_response();
        };
        let path = uri.path();
        let signed = (headers.get("organism-signature"))
            .is_some_and(|given| *given == signature(&secret, path, &body));
        if method != Method::POST || !signed {
            (
                run,
                Some((StatusCode::SERVICE_UNAVAILABLE, "down for a copy").into_response()),
            )
        } else {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let endpoint = path.strip_prefix(&format!("/__organism/{run}/")).unwrap();
            (run, copier(&mut state, endpoint, &body))
        }
    };
    let mut answer = match answer {
        Some(answer) => answer,
        None => std::future::pending().await,
    };
    answer
        .headers_mut()
        .insert("organism-copier", run.parse().unwrap());
    answer
}

/// The lowercase hex of the signature over `path` and the body's digest.
fn signature(secret: &str, path: &str, body: &[u8]) -> String {
    let secret: Vec<u8> = (0..secret.len() / 2)
        .map(|byte| u8::from_str_radix(&secret[2 * byte..2 * byte + 2], 16).unwrap())
        .collect();
    let key = hmac::Key::new(hmac::HMAC_SHA256, &secret);
    let message = format!("{path}\n{}", hex(&Sha256::digest(body)));
    hex(hmac::sign(&key, message.as_bytes()).as_ref())
}

/// The copier's answer, or `None` for none at all.
fn copier(state: &mut Cloudflare, endpoint: &str, body: &Value) -> Option<Response> {
    let alarm = |state: &Cloudflare| {
        let named = state.objects.iter();
        let mut of_it = named.filter(|(name, _)| body["id"] == cloudflare_id(name));
        of_it.next().map(|(_, alarm)| *alarm)
    };
    Some(match endpoint {
        "ids" => {
            let names = body["names"].as_array().unwrap().iter();
            let ids: Vec<String> = names
                .map(|name| cloudflare_id(name.as_str().unwrap()))
                .collect();
            axum::Json(json!({ "ids": ids })).into_response()
        }
        "inspect" => axum::Json(json!({ "empty": alarm(state).is_none() })).into_response(),
        "export" => {
            let Some(alarm) = alarm(state) else {
                return Some(StatusCode::NO_CONTENT.into_response());
            };
            let id = body["as"].as_str().unwrap();
            let object =
                format!("{{\"kind\":\"object\",\"id\":\"{id}\",\"schema\":[],\"sequence\":[]}}\n");
            let end = format!(
                "{{\"kind\":\"objectEnd\",\"id\":\"{id}\",\"rows\":0,\"keys\":0,\"alarm\":{alarm}}}\n"
            );
            match state.copies {
                Copies::Whole => Body::from(object + &end).into_response(),
                Copies::Fails => {
                    let error = "{\"control\":\"error\",\"message\":\"the object broke\"}\n";
                    Body::from(object + error).into_response()
                }
                Copies::Drops => Body::from(object).into_response(),
                Copies::Hangs => return None,
                Copies::Derived => {
                    let live = state.deployments[0][0].0.clone();
                    let version = state.versions[&live].clone();
                    state.versions.insert("derived".into(), version);
                    state.deployments.insert(0, vec![("derived".into(), 100.0)]);
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        axum::Json(json!({ "error": "moved" })),
                    )
                        .into_response()
                }
                Copies::Meanwhile => {
                    state.deployments.insert(0, vec![("v9".into(), 100.0)]);
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        axum::Json(json!({ "error": "moved" })),
                    )
                        .into_response()
                }
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    })
}
