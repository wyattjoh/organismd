//! A fake of the Cloudflare API routes that `organismctl cloudflare export` calls, and of the
//! copier Worker it uploads, each on a loopback port of its own. The Worker is apart, so that
//! one served by a real workerd from the uploaded modules can take its place.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State as Shared;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use ring::signature::{ED25519, UnparsedPublicKey};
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
    /// As `Derived`, and the URL doesn't answer as that version.
    Unseen,
    /// A split with the copier's version in it is deployed while it copies.
    Split,
    /// Somebody else deploys while it copies, and the URL answers no more.
    Deaf,
    /// The object can't be reached, however often it is asked.
    Unready,
    /// The answer starts after more than a minute.
    Slow,
}

/// When a deployment that is never answered takes effect.
#[derive(Clone, Copy)]
pub enum Lands {
    After(Duration),
    /// Just after the URL was next asked.
    AtProbe,
    /// Just before the version is deleted.
    AtDelete,
}

/// What happens to an upload of the copier.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Uploads {
    #[default]
    Answered,
    /// The answer takes two seconds.
    Slow,
    /// The version is made, and no answer comes.
    Silent,
    /// Somebody else deploys while it is made.
    Meanwhile,
    /// Somebody else deploys the copier's version, as the latest one.
    Deployed,
    /// Every later look at the deployments fails.
    Blind,
}

pub struct Cloudflare {
    /// Each version by its ID: as set up, or as uploaded.
    pub versions: BTreeMap<String, Value>,
    /// The one uploaded last, which only a later upload changes.
    pub latest: String,
    /// How many versions were uploaded.
    uploaded: usize,
    /// How many of those weren't the copier.
    standins: usize,
    /// From which upload of the Worker's own code on, counted from 1, all are refused.
    pub standin_refused_from: Option<usize>,
    /// Which upload of the Worker's own code is never answered.
    pub standin_silent: Option<usize>,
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
    /// When the first deployment takes effect, which is never answered.
    pub silent_swap: Option<Lands>,
    /// The versions of a deployment that has yet to take effect.
    pub pending: Option<(Lands, Vec<(String, f64)>)>,
    /// Just before which deployments, counted from 1, somebody else's take effect.
    pub other_before: Vec<usize>,
    /// Whether the second deployment fails, and somebody else's takes effect just after it.
    pub other_after_failed_restore: bool,
    /// Whether the second deployment takes effect without an answer, and somebody else then
    /// deploys `v9` and the earlier version again.
    pub rolled_back_after_restore: bool,
    /// How many looks don't show the second deployment yet.
    pub lagging_looks: usize,
    /// How many deployments are listed, at most.
    pub listed: usize,
    /// Whether the deployments are listed without their IDs.
    pub unnamed_deployments: bool,
    /// Just after which upload, counted from 1, somebody else puts a secret.
    pub secret_after: Option<usize>,
    /// After which upload, counted from 1, the latest version is read without its ID.
    pub latest_unnamed_after: Option<usize>,
    /// Just after which upload, counted from 1, somebody else uploads the version `other`.
    pub other_after: Option<usize>,
    /// After which upload, counted from 1, the latest version can't be read.
    pub latest_blind_after: Option<usize>,
    /// Whether the first deployment is refused.
    pub swap_refused: bool,
    /// How many looks at the deployments fail after the first deployment was asked for.
    pub blind_after_swap: usize,
    /// How many of the next looks at the deployments fail.
    pub failing_looks: usize,
    /// Whether every look at the deployments fails once a deletion was asked for.
    pub blind_after_delete: bool,
    /// Whether the Worker drops every request.
    pub deaf: bool,
    /// Whether it does once the recorded versions were deployed again.
    pub deaf_after_restore: bool,
    /// Whether the URL goes on answering as the copier, whatever is deployed after it.
    pub sticks: bool,
    /// The bindings of the copier it then answers as.
    stuck: Option<Value>,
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

impl Cloudflare {
    /// Uploads `version` as the latest one.
    pub fn add(&mut self, id: &str, version: Value) {
        self.versions.insert(id.into(), version);
        self.latest = id.into();
    }

    /// Somebody else deploys a version of their own: `v9`, then `v10`.
    pub fn deploy_other(&mut self) {
        let version = self.versions["v1"].clone();
        let id = if self.versions.contains_key("v9") {
            "v10"
        } else {
            "v9"
        };
        self.versions.insert(id.into(), version);
        self.deployments.insert(0, vec![(id.into(), 100.0)]);
    }

    /// As `wrangler versions secret put`: a version made from the latest, with one more secret.
    pub fn put_secret(&mut self, name: &str) {
        let mut version = self.versions[&self.latest].clone();
        let secret = json!({ "type": "secret_text", "name": name, "text": name });
        version["bindings"].as_array_mut().unwrap().push(secret);
        self.add(&format!("with-{name}"), version);
    }
}

fn secrets(version: &Value) -> BTreeSet<(String, String)> {
    let bindings = version["bindings"].as_array().into_iter().flatten();
    bindings
        .filter(|binding| {
            binding["type"]
                .as_str()
                .unwrap_or_default()
                .starts_with("secret_")
        })
        .map(|binding| (binding["name"].to_string(), binding["text"].to_string()))
        .collect()
}

/// A version as the API reads it: with what only it writes, without secrets' values.
fn read(id: &str, version: &Value, modules: bool) -> Value {
    let mut version = version.clone();
    for binding in version["bindings"].as_array_mut().into_iter().flatten() {
        if binding["type"] == "secret_text" {
            binding.as_object_mut().unwrap().remove("text");
        }
    }
    let object = version.as_object_mut().unwrap();
    if !modules {
        object.remove("modules");
    }
    object.insert("id".into(), id.into());
    object.insert("number".into(), 1.into());
    object.insert("created_on".into(), "2027-01-01T00:00:00Z".into());
    object.insert("source".into(), "api".into());
    object.insert("urls".into(), json!([]));
    object.insert("env".into(), json!({}));
    version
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
            "main_module": "index.js",
            "modules": [{
                "name": "index.js",
                "content_type": "application/javascript+module",
                "content_base64": "ZXhwb3J0IGRlZmF1bHQge307",
            }],
            "compatibility_date": "2024-01-01",
            "compatibility_flags": ["nodejs_compat"],
            "bindings": [
                { "type": "secret_text", "name": "API_KEY", "text": "key" },
                { "type": "plain_text", "name": "MODE", "text": "on" },
                { "type": "json", "name": "CONFIG", "json": {} },
                { "type": "kv_namespace", "name": "CACHE", "namespace_id": "kv" },
                { "type": "workflow", "name": "FLOW", "workflow_name": "flow", "class_name": "Flow" },
            ],
        });
        let namespace = |id: &str, class: &str| json!({ "id": id, "script": "shop", "class": class, "use_sqlite": true });
        let cloudflare = Arc::new(Mutex::new(Cloudflare {
            versions: BTreeMap::from([("v1".into(), version)]),
            latest: "v1".into(),
            uploaded: 0,
            standins: 0,
            standin_refused_from: None,
            standin_silent: None,
            deployments: vec![vec![("v1".into(), 100.0)]],
            namespaces: vec![namespace("ns-room", "Room"), namespace("ns-lobby", "Lobby")],
            stored: Vec::new(),
            objects: BTreeMap::new(),
            seen: Vec::new(),
            copies: Copies::Whole,
            uploads: Uploads::Answered,
            silent_swap: None,
            pending: None,
            other_before: Vec::new(),
            other_after_failed_restore: false,
            rolled_back_after_restore: false,
            lagging_looks: 0,
            listed: usize::MAX,
            unnamed_deployments: false,
            secret_after: None,
            latest_unnamed_after: None,
            other_after: None,
            latest_blind_after: None,
            swap_refused: false,
            blind_after_swap: 0,
            failing_looks: 0,
            blind_after_delete: false,
            deaf: false,
            deaf_after_restore: false,
            sticks: false,
            stuck: None,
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

/// With `null` lists, as Cloudflare's Durable Object lists answer.
fn ok(result: Value) -> Response {
    let body = json!({ "success": true, "errors": null, "messages": null, "result": result });
    axum::Json(body).into_response()
}

fn no(status: StatusCode, message: &str) -> Response {
    refusal(status, 10007, message)
}

fn refusal(status: StatusCode, code: u32, message: &str) -> Response {
    let error = json!({ "code": code, "message": message, "documentation_url": null });
    let body = json!({ "success": false, "errors": [error], "messages": null, "result": null });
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
    let (mut silent, mut slow) = (false, false);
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
            ) if state.failing_looks > 0 => {
                state.failing_looks -= 1;
                no(StatusCode::INTERNAL_SERVER_ERROR, "try again")
            }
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
                let count = state.deployments.len();
                let deployments = deployments.enumerate().map(|(at, mut made)| {
                    if !state.unnamed_deployments {
                        made["id"] = format!("deployment-{}", count - at).into();
                    }
                    made
                });
                let lags = state.deploys > 1 && state.lagging_looks > 0;
                let deployments: Vec<Value> = (deployments.skip(usize::from(lags)))
                    .take(state.listed)
                    .collect();
                state.lagging_looks -= usize::from(lags);
                ok(json!({ "deployments": deployments }))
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
                let latest = secrets(&state.versions[&state.latest]);
                let older = (versions.iter()).any(|(id, _)| secrets(&state.versions[id]) != latest);
                let forced = uri.query() == Some("force=true");
                match state.silent_swap {
                    _ if older && !forced => {
                        refusal(StatusCode::BAD_REQUEST, 10220, "a secret changed since")
                    }
                    Some(lands) if state.deploys == 1 => {
                        match lands {
                            Lands::After(after) => delay = Some((after, versions)),
                            _ => state.pending = Some((lands, versions)),
                        }
                        silent = true;
                        ok(json!({}))
                    }
                    _ if state.swap_refused && state.deploys == 1 => {
                        // The first look after it fails too.
                        state.failing_looks = state.blind_after_swap;
                        no(StatusCode::FORBIDDEN, "not allowed")
                    }
                    _ if state.other_after_failed_restore && state.deploys == 2 => {
                        state.deploy_other();
                        no(StatusCode::INTERNAL_SERVER_ERROR, "try again")
                    }
                    _ if state.rolled_back_after_restore && state.deploys == 2 => {
                        state.deployments.insert(0, versions.clone());
                        state.deploy_other();
                        state.deployments.insert(0, versions);
                        no(StatusCode::INTERNAL_SERVER_ERROR, "try again")
                    }
                    _ if state.restore_fails && state.deploys > 1 => {
                        no(StatusCode::INTERNAL_SERVER_ERROR, "try again")
                    }
                    _ => {
                        if state.other_before.contains(&state.deploys) {
                            state.deploy_other();
                        }
                        state.deployments.insert(0, versions);
                        if state.deploys == 1 {
                            state.failing_looks = state.blind_after_swap;
                        } else if state.deaf_after_restore {
                            state.deaf = true;
                        }
                        ok(json!({ "id": format!("deployment-{}", state.deployments.len()) }))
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
            ) => {
                let blind = (state.latest_blind_after).is_some_and(|after| state.uploaded >= after);
                let unnamed = (state.latest_unnamed_after)
                    .is_some_and(|after| *id == "latest" && state.uploaded >= after);
                let id = if *id == "latest" && blind {
                    "unreadable".to_string()
                } else if *id == "latest" {
                    state.latest.clone()
                } else {
                    id.to_string()
                };
                let modules = uri.query() == Some("include=modules");
                match state.versions.get(&id) {
                    Some(version) => {
                        let mut version = read(&id, version, modules);
                        if unnamed {
                            version.as_object_mut().unwrap().remove("id");
                        }
                        ok(version)
                    }
                    None => no(StatusCode::NOT_FOUND, "no such version"),
                }
            }
            ("POST", ["accounts", "acct", "workers", "workers", "shop", "versions"]) => {
                let (answer, unanswered) = upload(&mut state, body);
                silent = unanswered;
                slow = state.uploads == Uploads::Slow;
                answer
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
                if matches!(state.pending, Some((Lands::AtDelete, _))) {
                    let (_, versions) = state.pending.take().unwrap();
                    state.deployments.insert(0, versions);
                }
                if state.blind_after_delete {
                    state.failing_looks = usize::MAX;
                }
                let live = state.deployments[0].iter().any(|(live, _)| live == id);
                if live || *id == state.latest || state.delete_fails {
                    refusal(StatusCode::CONFLICT, 10339, "the version is in use")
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
                    "errors": null,
                    "messages": null,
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
    }
    if slow {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    if silent {
        std::future::pending::<()>().await;
    }
    answer
}

/// Makes a version of an upload, its `inherit` bindings taken from the versions they name, and
/// answers whether no answer is to come.
fn upload(state: &mut Cloudflare, mut body: Value) -> (Response, bool) {
    for binding in body["bindings"].as_array_mut().into_iter().flatten() {
        if binding["type"] != "inherit" {
            continue;
        }
        let from = binding["version_id"].as_str().unwrap();
        let from = state.versions.get(from).and_then(|version| {
            let bindings = version["bindings"].as_array()?;
            bindings.iter().find(|from| from["name"] == binding["name"])
        });
        match from {
            Some(from) => *binding = from.clone(),
            None => return (no(StatusCode::BAD_REQUEST, "nothing to inherit"), false),
        }
    }
    let names: Vec<&Value> = (body["bindings"].as_array().into_iter().flatten())
        .map(|binding| &binding["name"])
        .collect();
    if (1..names.len()).any(|at| names[..at].contains(&names[at])) {
        let answer = no(StatusCode::BAD_REQUEST, "a binding is there twice");
        return (answer, false);
    }
    let bindings = body["bindings"].as_array().into_iter().flatten();
    let copier = { bindings }.any(|binding| binding["name"] == "ORGANISM_OBJECTS");
    let mut silent = false;
    if !copier {
        state.standins += 1;
        if state
            .standin_refused_from
            .is_some_and(|from| state.standins >= from)
        {
            return (no(StatusCode::BAD_REQUEST, "not this one"), false);
        }
        silent = state.standin_silent == Some(state.standins);
    }
    state.uploaded += 1;
    let kind = if copier { "copier" } else { "standin" };
    let id = format!("{kind}-{}", state.uploaded);
    state.add(&id, body);
    if copier {
        if state.uploads == Uploads::Meanwhile {
            state.deploy_other();
        }
        if state.uploads == Uploads::Deployed {
            state.deployments.insert(0, vec![(id.clone(), 100.0)]);
        }
        if state.uploads == Uploads::Blind {
            state.failing_looks = usize::MAX;
        }
        silent = state.uploads == Uploads::Silent;
    }
    if state.secret_after == Some(state.uploaded) {
        state.put_secret("NEW");
    }
    if state.other_after == Some(state.uploaded) {
        // The same bindings, and other code.
        let mut version = state.versions["v1"].clone();
        version["modules"][0]["content_base64"] = "b3RoZXI=".into();
        state.add("other", version);
    }
    (ok(json!({ "id": id })), silent)
}

async fn worker(
    Shared(cloudflare): State,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut slow = false;
    let (run, answer): (String, Option<Response>) = {
        let deaf = cloudflare.lock().unwrap().deaf;
        // Without the lock, which a panic would poison.
        assert!(!deaf, "the connection is to be dropped");
        let mut state = cloudflare.lock().unwrap();
        record(&mut state, true, &method, &uri, &headers, &body);
        let live = state.deployments[0][0].0.clone();
        let bindings = state
            .versions
            .get(&live)
            .map(|version| version["bindings"].clone());
        let bindings = match state.stuck.clone() {
            Some(stuck) => Some(stuck),
            None => {
                let copier = live.starts_with("copier");
                state.stuck = bindings.clone().filter(|_| state.sticks && copier);
                bindings
            }
        };
        let text = |name: &str| {
            let bindings = bindings.as_ref()?.as_array()?;
            let binding = bindings.iter().find(|binding| binding["name"] == name)?;
            Some(binding["text"].as_str()?.to_string())
        };
        let (Some(run), Some(key)) = (text("ORGANISM_RUN"), text("ORGANISM_KEY")) else {
            if matches!(state.pending, Some((Lands::AtProbe, _))) {
                let (_, versions) = state.pending.take().unwrap();
                state.deployments.insert(0, versions);
            }
            return "the App".into_response();
        };
        let path = uri.path();
        let signed = (headers.get("organism-signature"))
            .is_some_and(|given| verifies(&key, given.to_str().unwrap(), path, &body));
        if method != Method::POST || !signed {
            (
                run,
                Some((StatusCode::SERVICE_UNAVAILABLE, "down for a copy").into_response()),
            )
        } else {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let endpoint = path.strip_prefix(&format!("/__organism/{run}/")).unwrap();
            slow = state.copies == Copies::Slow && endpoint == "export";
            (run, copier(&mut state, endpoint, &body))
        }
    };
    if slow {
        tokio::time::sleep(Duration::from_secs(62)).await;
    }
    let mut answer = match answer {
        Some(answer) => answer,
        None => std::future::pending().await,
    };
    answer
        .headers_mut()
        .insert("organism-copier", run.parse().unwrap());
    answer
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|byte| u8::from_str_radix(&text[2 * byte..2 * byte + 2], 16).unwrap())
        .collect()
}

/// Whether `signature` is the key's over `path` and the body's digest.
fn verifies(key: &str, signature: &str, path: &str, body: &[u8]) -> bool {
    let message = format!("{path}\n{}", hex(&Sha256::digest(body)));
    let key = UnparsedPublicKey::new(&ED25519, unhex(key));
    key.verify(message.as_bytes(), &unhex(signature)).is_ok()
}

/// A refusal, which ends the copy.
fn moved() -> Response {
    let body = axum::Json(json!({ "error": "moved" }));
    (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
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
                Copies::Whole | Copies::Slow => Body::from(object + &end).into_response(),
                Copies::Unready => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({ "error": "the object can't be reached: boom" })),
                )
                    .into_response(),
                Copies::Split => {
                    let live = state.deployments[0][0].0.clone();
                    let split = vec![(live, 50.0), ("v9".into(), 50.0)];
                    state.deployments.insert(0, split);
                    moved()
                }
                Copies::Fails => {
                    let error = "{\"control\":\"error\",\"message\":\"the object broke\"}\n";
                    Body::from(object + error).into_response()
                }
                Copies::Drops => Body::from(object).into_response(),
                Copies::Hangs => return None,
                Copies::Derived | Copies::Unseen => {
                    let live = state.deployments[0][0].0.clone();
                    let mut version = state.versions[&live].clone();
                    if state.copies == Copies::Unseen {
                        let bindings = version["bindings"].as_array_mut().unwrap();
                        bindings.retain(|binding| binding["name"] == "ORGANISM_OBJECTS");
                    }
                    state.add("derived", version);
                    state.deployments.insert(0, vec![("derived".into(), 100.0)]);
                    moved()
                }
                Copies::Meanwhile | Copies::Deaf => {
                    let version = state.versions["v1"].clone();
                    state.add("v9", version);
                    state.deployments.insert(0, vec![("v9".into(), 100.0)]);
                    state.deaf = state.copies == Copies::Deaf;
                    moved()
                }
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    })
}
