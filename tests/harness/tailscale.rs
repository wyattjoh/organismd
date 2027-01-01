//! Tailscale fakes: an HTTP server standing in for the Tailscale API, and a
//! `tailscaled` on PATH that serves a fake LocalAPI
//! (`tests/fixtures/fake-tailscaled.ts`, run with Bun). Neither reaches a
//! tailnet.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tempfile::TempDir;

/// The OAuth client secret the fake API accepts.
pub const CLIENT_SECRET: &str = "tskey-client-kFake1CNTRL-fakeclientsecretvalue";
/// The access token the fake Tailscale API hands out and accepts.
pub const ACCESS_TOKEN: &str = "fake-access-token";

#[derive(Default)]
struct Recorded {
    /// The body of every token request.
    token_requests: Vec<String>,
    /// The body of every key request that minted a key.
    keys: Vec<Value>,
    /// How many key requests still fail with a 500.
    failing_keys: usize,
    /// How long a minted key's answer takes.
    key_delay: std::time::Duration,
    /// Every service definition by name.
    services: BTreeMap<String, Value>,
    /// Every definition written, with its wall-clock time in milliseconds.
    defines: Vec<(Value, f64)>,
    /// How many definitions still fail with a 500.
    failing_defines: usize,
    /// The name of every service deleted.
    deletes: Vec<String>,
    /// How many deletions still fail with a 500.
    failing_deletes: usize,
    /// How many services were given addresses, to number the next.
    addressed: usize,
    /// How many definitions failed so.
    failed_defines: usize,
    /// How many definitions still take effect but answer a 500.
    failing_define_answers: usize,
    /// The devices file of the fake `tailscaled`s on the same tailnet, where
    /// a name is one device's or one service's.
    devices: Option<PathBuf>,
    /// The name of every service defined while a device had it.
    clashes: Vec<String>,
}

impl Recorded {
    /// Tells the fake `tailscaled`s on the same tailnet which names the
    /// services hold.
    fn share_names(&self) {
        if let Some(devices) = &self.devices {
            let names: Vec<&str> = (self.services.keys())
                .filter_map(|name| name.strip_prefix("svc:"))
                .collect();
            let path = format!("{}-services", devices.display());
            std::fs::write(path, json!(names).to_string()).unwrap();
        }
    }

    fn device_holds(&self, service: &str) -> bool {
        let Some(devices) = &self.devices else {
            return false;
        };
        let devices = std::fs::read_to_string(devices).unwrap_or_else(|_| "{}".to_string());
        let devices: Value = serde_json::from_str(&devices).unwrap();
        devices.get(service.trim_start_matches("svc:")).is_some()
    }
}

/// A fake Tailscale API on a loopback port, serving `POST
/// /api/v2/oauth/token`, `POST /api/v2/tailnet/-/keys`, and `GET`/`PUT
/// /api/v2/tailnet/-/services/{name}`, and `DELETE` of the latter. A
/// definition without `addrs` gets new ones, as a service created anew
/// would.
pub struct FakeTailscaleApi {
    pub url: String,
    recorded: Arc<Mutex<Recorded>>,
}

impl FakeTailscaleApi {
    pub fn start() -> Self {
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the fake Tailscale API");
        listener.set_nonblocking(true).unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/api/v2/oauth/token", post(token))
            .route("/api/v2/tailnet/-/keys", post(keys))
            .route(
                "/api/v2/tailnet/-/services/{name}",
                get(read_service).put(define_service).delete(delete_service),
            )
            .with_state(recorded.clone());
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
            recorded,
        }
    }

    /// Puts the devices of `fake` on the same tailnet, where a device can't
    /// take a service's name, nor a service a device's.
    pub fn share_tailnet(&self, fake: &FakeTailscaled) {
        let mut recorded = self.recorded.lock().unwrap();
        recorded.devices = Some(fake.dir.path().join("devices.json"));
        recorded.share_names();
    }

    /// The name of every service refused because a device had it.
    pub fn clashes(&self) -> Vec<String> {
        self.recorded.lock().unwrap().clashes.clone()
    }

    /// Fails the next `count` key requests with a 500.
    pub fn fail_keys(&self, count: usize) {
        self.recorded.lock().unwrap().failing_keys = count;
    }

    /// Has each key's answer take `delay` from now on, once it is recorded.
    pub fn delay_keys(&self, delay: std::time::Duration) {
        self.recorded.lock().unwrap().key_delay = delay;
    }

    pub fn token_requests(&self) -> Vec<String> {
        self.recorded.lock().unwrap().token_requests.clone()
    }

    /// The request body of every key minted so far.
    pub fn keys(&self) -> Vec<Value> {
        self.recorded.lock().unwrap().keys.clone()
    }

    /// Fails the next `count` service definitions with a 500.
    pub fn fail_defines(&self, count: usize) {
        self.recorded.lock().unwrap().failing_defines = count;
    }

    /// Applies the next `count` service definitions but answers each with a
    /// 500, so the caller can't tell that it took effect.
    pub fn fail_define_answers(&self, count: usize) {
        self.recorded.lock().unwrap().failing_define_answers = count;
    }

    /// Fails the next `count` service deletions with a 500.
    pub fn fail_deletes(&self, count: usize) {
        self.recorded.lock().unwrap().failing_deletes = count;
    }

    /// The name of every service deleted so far, oldest first.
    pub fn deletes(&self) -> Vec<String> {
        self.recorded.lock().unwrap().deletes.clone()
    }

    /// How many definitions failed with a 500 so far.
    pub fn failed_defines(&self) -> usize {
        self.recorded.lock().unwrap().failed_defines
    }

    /// Defines a service as someone other than organismd would.
    pub fn put_service(&self, definition: Value) {
        let name = definition["name"].as_str().unwrap().to_string();
        self.recorded
            .lock()
            .unwrap()
            .services
            .insert(name, definition);
    }

    /// Deletes a service as someone other than organismd would.
    pub fn remove_service(&self, name: &str) {
        self.recorded.lock().unwrap().services.remove(name);
    }

    /// The service named `name`, as last defined.
    pub fn service(&self, name: &str) -> Option<Value> {
        self.recorded.lock().unwrap().services.get(name).cloned()
    }

    /// Every definition organismd wrote, with its wall-clock time in
    /// milliseconds, oldest first.
    pub fn defines(&self) -> Vec<(Value, f64)> {
        self.recorded.lock().unwrap().defines.clone()
    }
}

async fn token(State(recorded): State<Arc<Mutex<Recorded>>>, body: String) -> Response {
    recorded.lock().unwrap().token_requests.push(body.clone());
    let expected = format!(
        "client_secret={}",
        CLIENT_SECRET.replace('-', "%2D").replace('_', "%5F")
    );
    if body != expected {
        return (StatusCode::UNAUTHORIZED, r#"{"error":"invalid_client"}"#).into_response();
    }
    axum::Json(json!({
        "access_token": ACCESS_TOKEN,
        "token_type": "Bearer",
        "expires_in": 3600,
    }))
    .into_response()
}

async fn keys(
    State(recorded): State<Arc<Mutex<Recorded>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let (n, kind, delay) = {
        let mut recorded = recorded.lock().unwrap();
        if recorded.failing_keys > 0 {
            recorded.failing_keys -= 1;
            return (StatusCode::INTERNAL_SERVER_ERROR, "fake outage").into_response();
        }
        let request: Value = serde_json::from_str(&body).expect("a JSON key request");
        // The kind of key is in its name, for the fake `tailscaled`.
        let kind = match request["capabilities"]["devices"]["create"]["ephemeral"] {
            Value::Bool(true) => "ephemeral",
            _ => "secret",
        };
        recorded.keys.push(request);
        (recorded.keys.len(), kind, recorded.key_delay)
    };
    tokio::time::sleep(delay).await;
    axum::Json(json!({ "id": format!("k{n}"), "key": format!("tskey-auth-fake{n}-{kind}") }))
        .into_response()
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {ACCESS_TOKEN}"))
}

/// What the real API answers about the service `name` when there is none: a
/// 400 when a device has the name.
fn no_service(recorded: &Recorded, name: &str) -> Response {
    match recorded.device_holds(name) {
        true => (
            StatusCode::BAD_REQUEST,
            r#"{"message":"name exists but is not a service"}"#,
        ),
        false => (StatusCode::NOT_FOUND, r#"{"message":"not found"}"#),
    }
    .into_response()
}

async fn read_service(
    State(recorded): State<Arc<Mutex<Recorded>>>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let recorded = recorded.lock().unwrap();
    match recorded.services.get(&name) {
        Some(service) => axum::Json(service.clone()).into_response(),
        None => no_service(&recorded, &name),
    }
}

async fn define_service(
    State(recorded): State<Arc<Mutex<Recorded>>>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let mut recorded = recorded.lock().unwrap();
    if recorded.failing_defines > 0 {
        recorded.failing_defines -= 1;
        recorded.failed_defines += 1;
        return (StatusCode::INTERNAL_SERVER_ERROR, "fake services outage").into_response();
    }
    if recorded.device_holds(&name) {
        recorded.clashes.push(name);
        return (StatusCode::BAD_REQUEST, "a device has this name").into_response();
    }
    let mut definition: Value = serde_json::from_str(&body).expect("a JSON service definition");
    assert_eq!(definition["name"], name.as_str(), "{definition}");
    if definition.get("addrs").is_none() {
        recorded.addressed += 1;
        let n = recorded.addressed;
        definition["addrs"] = json!([format!("100.100.0.{n}"), format!("fd7a:115c:a1e0::{n}")]);
    }
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        * 1000.0;
    recorded.defines.push((definition.clone(), at));
    recorded.services.insert(name, definition.clone());
    recorded.share_names();
    if recorded.failing_define_answers > 0 {
        recorded.failing_define_answers -= 1;
        return (StatusCode::INTERNAL_SERVER_ERROR, "fake lost answer").into_response();
    }
    axum::Json(definition).into_response()
}

async fn delete_service(
    State(recorded): State<Arc<Mutex<Recorded>>>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let mut recorded = recorded.lock().unwrap();
    if recorded.failing_deletes > 0 {
        recorded.failing_deletes -= 1;
        return (StatusCode::INTERNAL_SERVER_ERROR, "fake deletion outage").into_response();
    }
    if recorded.services.remove(&name).is_none() {
        return no_service(&recorded, &name);
    }
    recorded.share_names();
    recorded.deletes.push(name);
    StatusCode::OK.into_response()
}

/// A directory holding a fake `tailscaled` to put first on organismd's
/// PATH, and the log of everything it was asked.
pub struct FakeTailscaled {
    dir: TempDir,
}

impl FakeTailscaled {
    /// A fake `tailscaled` reporting `version`.
    pub fn new(version: &str) -> Self {
        let dir = TempDir::new().expect("create the fake tailscaled's dir");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tailscaled.ts");
        let bun = which("bun");
        let log = dir.path().join("log.jsonl");
        let script = format!(
            "#!/bin/sh\nFAKE_TAILSCALED_VERSION='{version}' FAKE_TAILSCALED_LOG='{}' FAKE_TAILNET_DEVICES='{}' exec '{}' '{}' \"$@\"\n",
            log.display(),
            dir.path().join("devices.json").display(),
            bun.display(),
            fixture.display()
        );
        let path = dir.path().join("tailscaled");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    /// `PATH` with the fake first.
    pub fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    /// Has a device organismd doesn't run hold `name` on the tailnet, or, with
    /// `held` false, no longer.
    pub fn hold_name(&self, name: &str, held: bool) {
        let path = self.dir.path().join("devices.json");
        let devices = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".to_string());
        let mut devices: Value = serde_json::from_str(&devices).unwrap();
        let devices_by_name = devices.as_object_mut().unwrap();
        match held {
            true => devices_by_name.insert(name.to_string(), json!("elsewhere")),
            false => devices_by_name.remove(name),
        };
        std::fs::write(&path, devices.to_string()).unwrap();
    }

    /// The names of the devices on the tailnet.
    pub fn devices(&self) -> Vec<String> {
        self.device_ids().into_keys().collect()
    }

    /// The id of each device on the tailnet by its name.
    pub fn device_ids(&self) -> BTreeMap<String, String> {
        let devices = std::fs::read(self.dir.path().join("devices.json")).unwrap();
        serde_json::from_slice(&devices).unwrap()
    }

    /// What every machine sees of the tailnet beside itself from now on; see
    /// `fake-tailscaled.ts`.
    pub fn set_tailnet(&self, tailnet: &Value) {
        let path = self.dir.path().join("tailnet.json");
        // Whole, since a machine may be reading it.
        let next = path.with_extension("next");
        std::fs::write(&next, tailnet.to_string()).unwrap();
        std::fs::rename(next, path).unwrap();
    }

    /// Has each login from now on take `delay` after the tailnet has given the
    /// device its name.
    pub fn delay_logins(&self, delay: std::time::Duration) {
        let path = self.dir.path().join("devices.json-login-delay");
        std::fs::write(path, delay.as_millis().to_string()).unwrap();
    }

    /// Has logins take no longer than they must again.
    pub fn stop_delaying_logins(&self) {
        std::fs::remove_file(self.dir.path().join("devices.json-login-delay")).unwrap();
    }

    /// Every spawn and LocalAPI call so far, oldest first.
    pub fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON log line"))
            .collect()
    }

    /// The events named `name`.
    pub fn events_named(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == name)
            .collect()
    }
}

/// The absolute path of `program` on PATH.
pub fn which(program: &str) -> PathBuf {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|dir| Path::new(dir).join(program))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{program} is not on PATH"))
}
