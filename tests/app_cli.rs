//! organismctl's App commands through a Unix-socket HTTP API, without workerd
//! or a bucket. Real-daemon behavior is covered in app_management.rs.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::FromRawFd as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, BufReader, Lines};
use tokio::net::UnixListener;
use tokio::process::{ChildStderr, Command};
use tokio::task::JoinHandle;

const ORGANISMCTL: &str = env!("CARGO_BIN_EXE_organismctl");
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

type Requests = Arc<Mutex<Vec<(String, String, Value)>>>;
const TOKEN: &str = "organism_secret-token-under-test";

struct Reply {
    status: StatusCode,
    body: Value,
    delay: Duration,
    /// Whether the connection ends before the answer does.
    lost: bool,
    /// Sent instead of `body`.
    stream: Option<Body>,
}

impl Reply {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap(),
            body,
            delay: Duration::ZERO,
            lost: false,
            stream: None,
        }
    }

    fn lost() -> Self {
        Self {
            lost: true,
            ..Self::new(200, Value::Null)
        }
    }
}

#[derive(Clone)]
struct Api {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    requests: Requests,
    authorizations: Arc<Mutex<Vec<String>>>,
}

async fn answer(State(api): State<Api>, request: Request) -> Response {
    let method = request.method().to_string();
    let path = request.uri().to_string();
    let request_authorization =
        (request.headers().get("authorization")).map(|value| value.to_str().unwrap().to_string());
    let bytes = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    if let Some(value) = request_authorization {
        api.authorizations.lock().unwrap().push(value);
    }
    api.requests.lock().unwrap().push((method, path, body));
    let reply = api
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Reply::new(500, json!({ "error": "unexpected request" })));
    tokio::time::sleep(reply.delay).await;
    if reply.lost {
        let cut = Err::<Vec<u8>, _>(std::io::Error::other("cut"));
        return Body::from_stream(futures::stream::iter([cut])).into_response();
    }
    if let Some(body) = reply.stream {
        return (reply.status, body).into_response();
    }
    if reply.status == StatusCode::NO_CONTENT {
        return (reply.status, Body::empty()).into_response();
    }
    (reply.status, Json(reply.body)).into_response()
}

struct Server {
    socket: PathBuf,
    requests: Requests,
    task: JoinHandle<()>,
    _dir: TempDir,
}

impl Server {
    fn new(replies: Vec<Reply>) -> Self {
        // macOS's default temp path can exceed the Unix-socket path limit.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().fallback(answer).with_state(Api {
            replies: Arc::new(Mutex::new(replies.into())),
            requests: requests.clone(),
            authorizations: Arc::default(),
        });
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            socket,
            requests,
            task,
            _dir: dir,
        }
    }

    async fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_stdin(args, Stdio::null()).await
    }

    async fn run_with_stdin(&self, args: &[&str], stdin: Stdio) -> std::process::Output {
        tokio::time::timeout(
            TEST_TIMEOUT,
            Command::new(ORGANISMCTL)
                .args(args)
                .env("ORGANISM_SOCKET", &self.socket)
                .env_remove("ORGANISM_URL")
                .env_remove("ORGANISM_API_TOKEN")
                .stdin(stdin)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("organismctl did not finish within 10 seconds")
        .expect("run organismctl")
    }

    fn requests(&self) -> Vec<(String, String, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn terminal_input(input: &str) -> (File, Stdio) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: the output pointers are valid; null optional arguments select defaults.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: openpty succeeded and ownership of both distinct descriptors is ours.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    master.write_all(input.as_bytes()).unwrap();
    (master, Stdio::from(slave))
}

fn shop() -> Value {
    json!({
        "name": "shop",
        "owner": "resource-id",
        "managedBy": { "stack": "Store", "stage": "prod" },
        "memoryMb": 256,
        "env": { "RUST_LOG": "info" },
        "deleting": false,
        "cleanupError": null,
        "nextCleanupRetry": null,
        "cleanupRetryRemainingMs": null,
        "version": "version-123456789",
        "artifact": "artifact-123456789",
        "port": 4000,
        "instances": [{
            "name": "0", "id": "shop.0", "pid": 123,
            "publicPort": 4000, "version": "version-123456789",
            "running": true, "ready": true, "health": "ready",
            "exitCode": null, "error": null, "restarts": 0,
            "memoryMb": 256
        }]
    })
}

#[tokio::test]
async fn deletion_requires_explicit_confirmation_and_reports_completed_cleanup() {
    let server = Server::new(vec![Reply::new(200, shop()), Reply::new(204, Value::Null)]);
    let refused = server.run(&["app", "delete", "shop"]).await;
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--yes"),
        "{refused:?}"
    );
    assert!(
        server.requests().is_empty(),
        "confirmation must precede any request"
    );

    let deleted = server.run(&["app", "delete", "shop", "--yes"]).await;
    assert!(deleted.status.success(), "{deleted:?}");
    assert!(
        String::from_utf8_lossy(&deleted.stdout).contains("Deleted App shop"),
        "{deleted:?}"
    );
    let warning = String::from_utf8_lossy(&deleted.stderr);
    assert!(
        warning.contains("Prefix") && warning.contains("persistent data"),
        "{warning}"
    );
    assert!(
        warning.contains("Store") && warning.contains("prod"),
        "{warning}"
    );
    assert_eq!(
        server.requests(),
        [
            ("GET".into(), "/apps/shop".into(), Value::Null),
            ("DELETE".into(), "/apps/shop".into(), Value::Null),
        ]
    );
}

#[tokio::test]
async fn incomplete_deletion_reports_pending_cleanup_without_repeating_delete() {
    let mut pending = shop();
    pending["deleting"] = json!(true);
    pending["cleanupError"] = json!("bucket unavailable");
    pending["cleanupRetryRemainingMs"] = json!(2500);
    let server = Server::new(vec![
        Reply::new(200, shop()),
        Reply::new(500, json!({ "error": "cleanup failed" })),
        Reply::new(200, pending),
    ]);
    let output = server.run(&["app", "delete", "shop", "--yes"]).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("deletion is pending") && error.contains("bucket unavailable"),
        "{error}"
    );
    assert!(
        error.contains("retry in 3s") && error.contains("cleanup failed"),
        "{error}"
    );
    assert_eq!(
        server.requests(),
        [
            ("GET".into(), "/apps/shop".into(), Value::Null),
            ("DELETE".into(), "/apps/shop".into(), Value::Null),
            ("GET".into(), "/apps/shop".into(), Value::Null),
        ]
    );
}

#[tokio::test]
async fn config_reports_the_committed_artifact_and_version() {
    let config = json!({
        "app": "shop", "version": "v1", "artifact": "a1",
        "config": { "compatibility_date": "2026-09-01", "vars": { "GREETING": "hello" } }
    });
    let server = Server::new(vec![Reply::new(200, config.clone())]);
    let output = server.run(&["app", "config", "shop"]).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        config
    );
    assert_eq!(
        server.requests(),
        [("GET".into(), "/apps/shop/config".into(), Value::Null)]
    );
}

#[tokio::test]
async fn updates_only_supplied_settings_and_can_clear_automatic_limits_and_env() {
    let server = Server::new(vec![
        Reply::new(200, shop()),
        Reply::new(200, shop()),
        Reply::new(200, shop()),
        Reply::new(200, shop()),
        Reply::new(200, shop()),
    ]);
    let output = server
        .run(&["app", "update", "shop", "--memory-mb", "256", "--json"])
        .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        shop()
    );

    let output = server
        .run(&[
            "app",
            "update",
            "shop",
            "--memory-mb",
            "512",
            "--env",
            "RUST_LOG=debug",
            "--env",
            "OTEL_RESOURCE_ATTRIBUTES=a=b",
            "--json",
        ])
        .await;
    assert!(output.status.success(), "{output:?}");
    let output = server
        .run(&[
            "app",
            "update",
            "shop",
            "--memory-mb",
            "auto",
            "--clear-env",
            "--json",
        ])
        .await;
    assert!(output.status.success(), "{output:?}");
    for switch in ["off", "on"] {
        let output = server
            .run(&["app", "update", "shop", "--record-requests", switch])
            .await;
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(
        server.requests(),
        [
            (
                "PATCH".into(),
                "/apps/shop".into(),
                json!({ "memoryMb": 256 })
            ),
            (
                "PATCH".into(),
                "/apps/shop".into(),
                json!({
                    "memoryMb": 512,
                    "env": { "RUST_LOG": "debug", "OTEL_RESOURCE_ATTRIBUTES": "a=b" }
                })
            ),
            (
                "PATCH".into(),
                "/apps/shop".into(),
                json!({ "memoryMb": null, "env": {} })
            ),
            (
                "PATCH".into(),
                "/apps/shop".into(),
                json!({ "recordRequests": false })
            ),
            (
                "PATCH".into(),
                "/apps/shop".into(),
                json!({ "recordRequests": true })
            ),
        ]
    );
}

#[tokio::test]
async fn shows_readable_settings_instances_and_pending_cleanup_without_env_values() {
    let mut app = shop();
    app["env"] = json!({ "RUST_LOG": "do-not-print-this-value" });
    app["deleting"] = json!(true);
    app["cleanupError"] = json!("bucket unavailable");
    app["cleanupRetryRemainingMs"] = json!(2500);
    app["recordRequests"] = json!(false);
    let server = Server::new(vec![Reply::new(200, app)]);
    let output = server.run(&["app", "show", "shop"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.starts_with("APP "), "{text}");
    assert!(
        text.lines()
            .any(|line| line.starts_with("RECORD REQUESTS") && line.ends_with("off")),
        "{text}"
    );
    for value in [
        "shop",
        "PORT",
        "4000",
        "version-123456789",
        "artifact-123456789",
        "resource-id",
        "Store / prod",
        "256",
        "RUST_LOG",
        "deleting",
        "bucket unavailable",
        "retry in 3s",
        "shop/0",
        "ready",
    ] {
        assert!(text.contains(value), "missing {value}: {text}");
    }
    assert!(!text.contains("do-not-print-this-value"), "{text}");
}

#[tokio::test]
async fn interactive_deletion_requires_the_exact_app_name() {
    let server = Server::new(vec![
        Reply::new(200, shop()),
        Reply::new(200, shop()),
        Reply::new(204, Value::Null),
    ]);
    let (_terminal, stdin) = terminal_input(" shop\n");
    let refused = server
        .run_with_stdin(&["app", "delete", "shop"], stdin)
        .await;
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("confirmation did not match"),
        "{refused:?}"
    );
    assert_eq!(server.requests().len(), 1);
    let (_terminal, stdin) = terminal_input("shop\n");
    let confirmed = server
        .run_with_stdin(&["app", "delete", "shop"], stdin)
        .await;
    assert!(confirmed.status.success(), "{confirmed:?}");
    assert_eq!(
        server.requests(),
        [
            ("GET".into(), "/apps/shop".into(), Value::Null),
            ("GET".into(), "/apps/shop".into(), Value::Null),
            ("DELETE".into(), "/apps/shop".into(), Value::Null),
        ]
    );
}

#[tokio::test]
async fn missing_apps_are_not_deleted() {
    let server = Server::new(vec![Reply::new(
        404,
        json!({ "error": "App shop does not exist" }),
    )]);
    let output = server.run(&["app", "delete", "shop", "--yes"]).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("does not exist"),
        "{output:?}"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        server.requests(),
        [("GET".into(), "/apps/shop".into(), Value::Null)]
    );
}

#[tokio::test]
async fn deletion_errors_distinguish_absent_active_and_unknown_apps() {
    for (reply, expected) in [
        (Reply::new(404, Value::Null), "App is no longer present"),
        (Reply::new(200, shop()), "App is not marked deleting"),
        (
            Reply::new(503, Value::Null),
            "could not determine whether deletion started",
        ),
        (
            Reply::new(200, json!({})),
            "could not decode deletion state",
        ),
    ] {
        let server = Server::new(vec![
            Reply::new(200, shop()),
            Reply::new(500, json!({ "error": "cleanup failed" })),
            reply,
        ]);
        let output = server.run(&["app", "delete", "shop", "--yes"]).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains(expected) && error.contains("cleanup failed"),
            "{error}"
        );
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|request| request.0 == "DELETE")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn timed_out_deletion_observes_pending_cleanup_without_retrying_delete() {
    let mut pending = shop();
    pending["deleting"] = json!(true);
    let mut delayed = Reply::new(204, Value::Null);
    delayed.delay = Duration::from_secs(5);
    let server = Server::new(vec![
        Reply::new(200, shop()),
        delayed,
        Reply::new(200, pending),
    ]);
    let output = server
        .run(&["app", "delete", "shop", "--yes", "--timeout-seconds", "1"])
        .await;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("timed out") && error.contains("deletion is pending"),
        "{error}"
    );
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|request| request.0 == "DELETE")
            .count(),
        1
    );
}

#[tokio::test]
async fn invalid_updates_and_timeouts_are_rejected_before_any_request() {
    let server = Server::new(vec![]);
    for flags in [
        vec![],
        vec!["--json"],
        vec!["--instances", "1"],
        vec!["--memory-mb", "0"],
        vec!["--placement-weight", "2"],
        vec!["--placement-weight", "auto"],
        vec!["--env", "invalid"],
        vec!["--env", "=value"],
        vec!["--env", "KEY=value", "--clear-env"],
        vec!["--env", "KEY=a", "--env", "KEY=b"],
        vec!["--memory-mb", "1", "--timeout-seconds", "0"],
    ] {
        let args = [&["app", "update", "shop"][..], &flags].concat();
        let output = server.run(&args).await;
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn app_names_are_encoded_as_a_single_path_segment() {
    let server = Server::new(vec![Reply::new(200, shop())]);
    let output = server
        .run(&["app", "show", "shop/other?x=1", "--json"])
        .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        server.requests(),
        [(
            "GET".into(),
            "/apps/shop%2Fother%3Fx%3D1".into(),
            Value::Null
        )]
    );
}

#[tokio::test]
async fn socket_and_timeout_flags_work_before_and_after_the_app_subcommand() {
    let server = Server::new(vec![Reply::new(200, shop()), Reply::new(200, shop())]);
    let socket = server.socket.to_str().unwrap();
    for args in [
        vec![
            "app",
            "--socket",
            socket,
            "--timeout-seconds",
            "2",
            "show",
            "shop",
        ],
        vec![
            "app",
            "show",
            "shop",
            "--socket",
            socket,
            "--timeout-seconds",
            "2",
        ],
    ] {
        let output = server.run(&args).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    let missing = server.socket.with_extension("missing");
    let output = server
        .run(&["app", "show", "shop", "--socket", missing.to_str().unwrap()])
        .await;
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("connect to organismd"),
        "{output:?}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_timed_out_update_points_at_the_apps_roll() {
    let mut delayed = Reply::new(200, shop());
    delayed.delay = Duration::from_secs(5);
    let server = Server::new(vec![delayed]);
    let output = server
        .run(&[
            "app",
            "update",
            "shop",
            "--env",
            "ROLLED=yes",
            "--timeout-seconds",
            "1",
        ])
        .await;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("still be rolling the change out")
            && error.contains("organismctl app show shop")
            && error.contains("timed out"),
        "{error}"
    );
}

#[tokio::test]
async fn config_reports_null_when_no_artifact_is_known() {
    let config = json!({ "app": "shop", "version": null, "artifact": null, "config": null });
    let server = Server::new(vec![Reply::new(200, config.clone())]);
    let output = server.run(&["app", "config", "shop", "--json"]).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        config
    );
    assert_eq!(
        output.stdout.iter().filter(|&&byte| byte == b'\n').count(),
        1
    );
}

#[tokio::test]
async fn api_failures_are_reported_without_success_output() {
    let server = Server::new(vec![
        Reply::new(404, json!({ "error": "missing App" })),
        Reply::new(500, json!({ "error": "missing Artifact" })),
        Reply::new(409, json!({ "error": "budget exceeded" })),
    ]);
    for (args, reason) in [
        (vec!["app", "show", "shop"], "missing App"),
        (vec!["app", "config", "shop"], "missing Artifact"),
        (
            vec!["app", "update", "shop", "--memory-mb", "4096"],
            "budget exceeded",
        ),
    ] {
        let output = server.run(&args).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
}

#[tokio::test]
async fn status_keeps_its_existing_node_and_cleanup_output() {
    let mut app = shop();
    app["converged"] = json!(true);
    app["deleting"] = json!(true);
    app["cleanupError"] = json!("bucket unavailable");
    app["cleanupRetryRemainingMs"] = json!(2500);
    let server = Server::new(vec![Reply::new(200, json!({ "apps": [app] }))]);
    let output = server.run(&["status"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "CONVERGED",
        "shop (deleting)",
        "shop/0",
        "ready",
        "shop: cleanup failed: bucket unavailable; retry in 3s",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(!text.contains("HOSTS"), "{text}");
}

#[tokio::test]
async fn status_and_show_report_each_apps_tailscale_service() {
    let worker = |script: &str, service: Value| json!([{ "role": "primary", "script": script, "artifact": "a1", "service": service }]);
    let mut served = shop();
    served["workers"] = worker(
        "shop",
        json!({
            "service": "svc:shop",
            "url": "https://shop.example.ts.net",
            "state": "awaitingApproval",
            "error": null,
        }),
    );
    let mut cart = shop();
    cart["name"] = json!("cart");
    cart["workers"] = worker(
        "cart",
        json!({
            "service": "svc:cart",
            "url": null,
            "state": "conflict",
            "error": "Tailscale Service svc:cart exists and organismd didn't define it",
        }),
    );
    let server = Server::new(vec![
        Reply::new(200, json!({ "apps": [served.clone(), cart] })),
        Reply::new(200, served),
    ]);
    let output = server.run(&["status"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "SERVICE",
        "svc:shop",
        "awaitingApproval",
        "https://shop.example.ts.net",
        "conflict",
        "cart: svc:cart: Tailscale Service svc:cart exists and organismd didn't define it",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let output = server.run(&["app", "show", "shop"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "TAILSCALE SERVICE",
        "svc:shop",
        "SERVICE STATE",
        "awaitingApproval",
        "SERVICE URL",
        "https://shop.example.ts.net",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(!text.contains("SERVICE ERROR"), "{text}");
}

#[tokio::test]
async fn app_show_reports_committed_access_in_text_and_json_and_omits_removed_access() {
    let access = json!({ "mode": "tailnet", "policyCount": 2, "digest": "a".repeat(64) });
    let mut gated = shop();
    gated["workers"] = json!([
        { "role": "primary", "script": "shop", "artifact": "a1", "access": access },
        { "role": "router", "script": "organism-router", "artifact": "r1" }
    ]);
    let server = Server::new(vec![
        Reply::new(200, gated.clone()),
        Reply::new(200, gated),
        Reply::new(200, shop()),
    ]);
    let output = server.run(&["app", "show", "shop"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.matches("WORKER ACCESS").count(), 1, "{text}");
    for expected in [
        "tailnet",
        "ACCESS POLICY COUNT",
        "ACCESS DIGEST",
        access["digest"].as_str().unwrap(),
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let output = server.run(&["app", "show", "shop", "--json"]).await;
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["workers"][0]["access"], access);
    assert!(value["workers"][1].get("access").is_none());
    let output = server.run(&["app", "show", "shop"]).await;
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("WORKER ACCESS"));
}

#[tokio::test]
async fn status_omits_services_when_no_app_has_one() {
    let server = Server::new(vec![Reply::new(200, json!({ "apps": [shop()] }))]);
    let output = server.run(&["status"]).await;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!text.contains("SERVICE"), "{text}");
}

#[tokio::test]
async fn shows_an_app_as_json() {
    let server = Server::new(vec![Reply::new(200, shop())]);
    let output = server.run(&["app", "show", "shop", "--json"]).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        shop()
    );
    assert_eq!(
        server.requests(),
        [("GET".into(), "/apps/shop".into(), Value::Null)]
    );
}

#[tokio::test]
async fn errors_are_listed_without_what_a_terminal_would_act_on() {
    let answer = json!({
        "app": "shop",
        "errors": {
            "types": [{ "type": "TypeError", "count": 12 }, { "type": "HTTP 5xx", "count": 3 }],
            "messages": [
                { "type": "TypeError", "message": "bad \u{1b}[2J \u{9b}0m \u{202e}end", "count": 12 }
            ]
        }
    });
    let none = json!({ "app": "shop", "errors": { "types": [], "messages": [] } });
    let server = Server::new(vec![
        Reply::new(200, answer.clone()),
        Reply::new(200, answer),
        Reply::new(200, none),
    ]);

    let table = server.run(&["app", "errors", "shop"]).await;
    assert!(table.status.success(), "{table:?}");
    let table = String::from_utf8(table.stdout).unwrap();
    assert_eq!(
        table,
        "COUNT  TYPE\n12     TypeError\n3      HTTP 5xx\n\n\
         COUNT  TYPE       MESSAGE\n12     TypeError  bad \u{fffd}[2J \u{fffd}0m \u{fffd}end\n"
    );

    let json = server
        .run(&["app", "errors", "shop", "--range", "30d", "--json"])
        .await;
    assert!(json.status.success(), "{json:?}");
    let text = String::from_utf8(json.stdout).unwrap();
    assert!(
        !text
            .trim_end()
            .contains(|c: char| c.is_control() || c == '\u{202e}'),
        "{text:?}"
    );
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["range"], "30d");
    assert_eq!(json["errors"]["types"][0]["count"], 12);

    let empty = server
        .run(&["app", "errors", "shop", "--range", "7d"])
        .await;
    assert_eq!(empty.stdout, b"No errors in the last 7d.\n", "{empty:?}");

    let paths: Vec<_> = server
        .requests()
        .into_iter()
        .map(|(_, path, _)| path)
        .collect();
    assert_eq!(
        paths,
        [
            "/apps/shop/metrics?range=24h",
            "/apps/shop/metrics?range=30d",
            "/apps/shop/metrics?range=7d"
        ]
    );
}

/// The scripted API behind a TCP listener, as organismd's `api.listen` is.
struct Remote {
    url: String,
    api: Api,
    task: JoinHandle<()>,
}

impl Remote {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let api = Api {
            replies: Arc::new(Mutex::new(replies.into())),
            requests: Requests::default(),
            authorizations: Arc::default(),
        };
        let router = Router::new().fallback(answer).with_state(api.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { url, api, task }
    }

    fn paths(&self) -> Vec<String> {
        let requests = self.api.requests.lock().unwrap();
        requests.iter().map(|(_, path, _)| path.clone()).collect()
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Runs organismctl with only `env` naming where organismd is.
async fn organismctl(env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    let mut command = Command::new(ORGANISMCTL);
    command
        .args(args)
        .env_remove("ORGANISM_SOCKET")
        .env_remove("ORGANISM_URL")
        .env_remove("ORGANISM_API_TOKEN")
        .envs(env.iter().copied())
        // A proxy would be another place the token could go.
        .env("http_proxy", "http://127.0.0.1:1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(TEST_TIMEOUT, command.output())
        .await
        .expect("organismctl did not finish within 10 seconds")
        .expect("run organismctl")
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const LIST: &[&str] = &["d1", "shop", "migrations", "list", "db", "--json"];

#[tokio::test]
async fn d1_runs_over_the_tcp_api_named_by_the_environment() {
    let remote = Remote::new(vec![
        Reply::new(200, json!([{"results": [{"answer": 7}]}])),
        Reply::new(200, json!([])),
    ])
    .await;
    let url = format!("{}/behind/a/proxy/", remote.url);
    let env = [
        ("ORGANISM_URL", url.as_str()),
        ("ORGANISM_API_TOKEN", TOKEN),
    ];
    let output = organismctl(
        &env,
        &[
            "d1",
            "shop",
            "execute",
            "db",
            "--command",
            "SELECT 7",
            "--json",
        ],
    )
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout, b"[{\"results\":[{\"answer\":7}]}]\n");
    assert!(
        stderr(&output).contains(url.trim_end_matches('/')),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains(TOKEN));
    let output = organismctl(&env, LIST).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout, b"[]\n");
    assert_eq!(
        remote.paths(),
        [
            "/behind/a/proxy/apps/shop/d1/db/query",
            "/behind/a/proxy/apps/shop/d1/db/migrations"
        ]
    );
    assert_eq!(
        *remote.api.authorizations.lock().unwrap(),
        [format!("Bearer {TOKEN}"), format!("Bearer {TOKEN}")]
    );
}

/// The schema that an import reads, of a database that holds these tables.
fn schema(tables: Value) -> Reply {
    let none = json!({ "results": [] });
    let staged = json!({ "results": [{ "staged": "[]" }] });
    let tables = json!({ "results": tables });
    Reply::new(200, json!([tables, none, none, none, staged, none]))
}

/// What organismd answers an import until it writes: the App's Workers, no
/// tracking table, one table with `rows` rows, and the App with a Ceiling.
fn before_an_import(rows: u64, ceiling_mb: u64) -> Vec<Reply> {
    let none = json!({ "results": [] });
    let config = json!({ "d1_databases": [{ "binding": "DB", "database_name": "db" }] });
    let mut app = shop();
    app["instances"][0]["memoryMb"] = json!(ceiling_mb);
    vec![
        Reply::new(200, json!({ "workers": [{ "config": config }] })),
        Reply::new(200, json!([none, { "results": [{ "schema": "[]" }] }])),
        Reply::new(200, json!([none])),
        schema(json!([{ "name": "files" }])),
        Reply::new(200, json!([{ "results": [{ "n": rows }] }])),
        Reply::new(200, app),
    ]
}

#[tokio::test]
async fn d1_import_refuses_a_dump_too_large_for_the_ceiling_unless_forced() {
    let dir = TempDir::new().unwrap();
    let dump = |name: &str, rows: &str| {
        let path = dir.path().join(name);
        let sql = format!("CREATE TABLE files (body); INSERT INTO files VALUES {rows};");
        std::fs::write(&path, sql).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let small = dump("small.sql", "('a few bytes')");
    let large = dump("large.sql", &["(zeroblob(5000000))"; 20].join(","));
    let import = async |path: &str, rows, ceiling_mb, flags: &[&str]| {
        let mut replies = before_an_import(rows, ceiling_mb);
        // The first write fails, and there is nothing to clean up after it.
        replies.extend([d1_error("full: SQLITE_FULL"), d1_error(NO_MARKER)]);
        let server = Server::new(replies);
        let args = [&["d1", "shop", "import", "db", path], flags].concat();
        let output = server.run(&args).await;
        let wrote = server.requests().iter().any(|(_, _, body)| {
            let sql = body.to_string();
            sql.contains("CREATE TABLE") || sql.contains("INSERT INTO")
        });
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        (output.status.code(), stdout, stderr(&output), wrote)
    };

    let (code, stdout, error, wrote) = import(&large, 0, 128, &[]).await;
    assert_eq!(code, Some(1), "{error}");
    assert!(stdout.is_empty() && !wrote, "{stdout}");
    for part in ["128 MB", "automatic share", "--force"] {
        assert!(error.contains(part), "{part}: {error}");
    }
    let (_, command) = (error.split_once("`organismctl app update shop --memory-mb ")).unwrap();
    let suggested: u64 = command.split_once('`').unwrap().0.parse().unwrap();
    assert!((129..1024).contains(&suggested), "{error}");

    let (code, report, _, wrote) = import(&large, 0, 128, &["--check"]).await;
    assert_eq!(code, Some(1), "{report}");
    assert!(report.contains(command.split_once('`').unwrap().0));
    assert!(report.contains("would be refused") && !wrote, "{report}");
    // It compares with the need itself, which the suggestion rounds up.
    let (_, needed) = report.split_once("needs about ").unwrap();
    let needed: u64 = needed.split_once(" MB").unwrap().0.parse().unwrap();
    assert!(needed < suggested, "{report}");
    let (code, ..) = import(&large, 0, needed - 1, &["--check"]).await;
    assert_eq!(code, Some(1));
    for enough in [needed, suggested] {
        let (code, report, _, wrote) = import(&large, 0, enough, &["--check"]).await;
        assert_eq!(code, Some(0), "{report}");
        assert!(!report.contains("memory") && !wrote, "{report}");
    }

    // The estimate is all that --force passes, and it says what may happen.
    let (code, report, _, wrote) = import(&large, 0, 128, &["--check", "--force"]).await;
    assert_eq!(code, Some(0), "{report}");
    assert!(report.contains("128 MB") && !wrote, "{report}");
    let (code, report, ..) = import(&large, 3, 128, &["--check", "--force"]).await;
    assert_eq!(code, Some(1), "{report}");
    assert!(report.contains("--replace"), "{report}");
    let (_, _, progress, wrote) = import(&large, 0, 128, &["--force"]).await;
    assert!(progress.contains("128 MB") && wrote, "{progress}");

    // The least that an App can have.
    let (code, report, ..) = import(&small, 0, 1, &["--check"]).await;
    assert_eq!(code, Some(0), "{report}");

    // The swap builds the indexes in one transaction, which D1 holds in memory,
    // so they need more than the same bytes of rows.
    let texts: Vec<_> = (0..10_000).map(|n| format!("('{n:01000}')")).collect();
    let texts = texts.join(",");
    let plain = dump("plain.sql", &texts);
    let index =
        format!("{texts}; CREATE INDEX by_body ON files (body); CREATE TABLE dbstat (name)");
    let indexed = dump("indexed.sql", &index);
    let mut needs = Vec::new();
    for path in [&plain, &indexed] {
        let (_, report, ..) = import(path, 0, 1, &["--check"]).await;
        let (_, needed) = report.split_once("needs about ").expect(&report);
        needs.push(needed.split_once(" MB").unwrap().0.parse::<u64>().unwrap());
    }
    assert!(needs[1] > needs[0] + 50, "{needs:?}");
}

/// What D1 refuses a batch with.
fn d1_error(message: &str) -> Reply {
    let message = format!("D1 database \"db\": {message}");
    Reply::new(400, json!({ "error": message }))
}

fn ok() -> Reply {
    Reply::new(200, json!([]))
}

fn slow(seconds: u64) -> Reply {
    Reply {
        delay: Duration::from_secs(seconds),
        ..ok()
    }
}

/// The rows that the App's table holds after the import of [`Import`].
fn counted() -> Reply {
    Reply::new(200, json!([{ "results": [{ "n": 1 }] }]))
}

/// What the database holds after that import, or with another column.
fn contents(column: &str) -> Reply {
    let contents = json!([["table", "files", format!("[\"{column} \"]")]]).to_string();
    Reply::new(200, json!([{ "results": [{ "contents": contents }] }]))
}

/// What organismd answers while an import removes its tables: the schema twice,
/// then the drop.
fn cleanup() -> Vec<Reply> {
    let none = json!({ "results": [] });
    vec![Reply::new(200, json!([none])), schema(json!([])), ok()]
}

/// An import of one row against the scripted API, whose temporary directory it
/// must leave empty.
struct Import {
    server: Server,
    child: tokio::process::Child,
    files: TempDir,
}

impl Import {
    /// Answers what comes before the claim, and then `replies`: to the claim,
    /// the temporary tables, the one batch, the swap and so on.
    fn start(replies: Vec<Reply>) -> Self {
        let sql = "CREATE TABLE files (body); INSERT INTO files VALUES ('the only row');";
        Self::start_with(sql, replies)
    }

    fn start_with(sql: &str, replies: Vec<Reply>) -> Self {
        Self::start_under(libc::SIG_DFL, sql, replies)
    }

    /// Starts it with SIGHUP ignored or not, which the tests may be themselves.
    fn start_under(hangup: libc::sighandler_t, sql: &str, replies: Vec<Reply>) -> Self {
        let files = TempDir::new().unwrap();
        let (dump, temporary) = (files.path().join("dump.sql"), files.path().join("tmp"));
        std::fs::write(&dump, sql).unwrap();
        std::fs::create_dir(&temporary).unwrap();
        let mut all = before_an_import(0, 128);
        all.extend(replies);
        let server = Server::new(all);
        let mut command = Command::new(ORGANISMCTL);
        command
            .args(["d1", "shop", "import", "db"])
            .arg(dump)
            .env("TMPDIR", temporary)
            .env("ORGANISM_SOCKET", &server.socket)
            .env_remove("ORGANISM_URL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: signal is safe to call between fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::signal(libc::SIGHUP, hangup);
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        Self {
            server,
            child,
            files,
        }
    }

    fn temporary_files(&self) -> usize {
        let files = std::fs::read_dir(self.files.path().join("tmp")).unwrap();
        files.count()
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = self.child.id().unwrap() as libc::pid_t;
        // SAFETY: kill takes no pointers, and the child is not reaped yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// How many requests hold this SQL.
    fn sent(&self, sql: &str) -> usize {
        holding(&self.server.requests(), sql)
    }

    async fn wait_until(&self, done: impl Fn(&Self) -> bool) {
        let wait = async {
            while !done(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(TEST_TIMEOUT, wait).await.unwrap();
    }

    /// Reads what it prints to standard error, up to a line with `part`.
    async fn read_until(&mut self, part: &str) -> Lines<BufReader<ChildStderr>> {
        let mut lines = BufReader::new(self.child.stderr.take().unwrap()).lines();
        let read = async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains(part) {
                    return;
                }
            }
            panic!("it does not print {part:?}");
        };
        tokio::time::timeout(TEST_TIMEOUT, read).await.unwrap();
        lines
    }

    /// The exit code, and what it printed to both streams.
    async fn end(self) -> (Option<i32>, String, Vec<(String, String, Value)>) {
        let output = tokio::time::timeout(TEST_TIMEOUT, self.child.wait_with_output());
        let output = output.await.expect("the import did not end").unwrap();
        let left = std::fs::read_dir(self.files.path().join("tmp")).unwrap();
        assert_eq!(left.count(), 0, "temporary files are left");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let printed = format!("{stdout}{}", stderr(&output));
        (output.status.code(), printed, self.server.requests())
    }
}

/// How many of the requests hold this SQL.
fn holding(requests: &[(String, String, Value)], sql: &str) -> usize {
    let bodies = requests.iter().map(|(_, _, body)| body.to_string());
    bodies.filter(|body| body.contains(sql)).count()
}

const ROW: &str = "the only row";
const SWAP: &str = "RENAME TO";
const UNCHANGED: &str = "live data unchanged";
const UNCLEAR: &str = "not clear whether the import took effect";
const NO_MARKER: &str = "no such table: _organism_import: SQLITE_ERROR";

#[tokio::test]
async fn d1_import_never_sends_a_batch_again_after_a_lost_reply() {
    let mut replies = vec![ok(), ok(), Reply::lost(), ok()];
    replies.extend(cleanup());
    let (code, printed, requests) = Import::start(replies).end().await;
    assert_eq!(code, Some(1), "{printed}");
    assert!(printed.contains(UNCHANGED), "{printed}");
    assert!(!printed.contains("temporary tables"), "{printed}");
    assert_eq!(holding(&requests, ROW), 1);
    assert_eq!(holding(&requests, SWAP), 0);

    // It can't clean up either, and says so.
    let refused = Reply::new(403, json!({ "error": "no longer allowed" }));
    let replies = vec![ok(), ok(), Reply::lost(), refused];
    let (code, printed, requests) = Import::start(replies).end().await;
    assert_eq!(code, Some(1), "{printed}");
    for part in [
        UNCHANGED,
        "temporary tables may be left",
        "no longer allowed",
    ] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
    assert_eq!(holding(&requests, ROW), 1);
}

#[tokio::test]
async fn d1_import_finds_out_whether_a_swap_without_an_answer_took_effect() {
    let busy = || {
        let error = "App shop has no running workerd Instance";
        Reply::new(503, json!({ "error": error }))
    };
    let forbidden = || Reply::new(403, json!({ "error": "no longer allowed" }));
    let dropped = |mut replies: Vec<Reply>| {
        // The run is abandoned once more before its tables go.
        replies.push(ok());
        replies.extend(cleanup());
        replies
    };
    let (imported, unchanged, unclear) = (Some(0), Some(1), None);
    let cases = [
        (
            "applied",
            vec![
                Reply::lost(),
                d1_error(NO_MARKER),
                contents("body"),
                counted(),
                counted(),
            ],
            imported,
        ),
        // Another import has ended since.
        (
            "replaced by another schema",
            vec![Reply::lost(), d1_error(NO_MARKER), contents("other")],
            unclear,
        ),
        (
            "replaced by other rows",
            vec![
                Reply::lost(),
                d1_error(NO_MARKER),
                contents("body"),
                Reply::new(200, json!([{ "results": [{ "n": 2 }] }])),
            ],
            unclear,
        ),
        ("not applied", dropped(vec![Reply::lost(), ok()]), unchanged),
        // The question's own answer is lost, and the Instance restarts.
        (
            "asked again",
            dropped(vec![Reply::lost(), Reply::lost(), busy(), ok()]),
            unchanged,
        ),
        (
            "applied, asked again",
            vec![
                Reply::lost(),
                Reply::lost(),
                d1_error("Network connection lost."),
                d1_error(NO_MARKER),
                Reply::lost(),
                contents("body"),
                counted(),
                counted(),
            ],
            imported,
        ),
        (
            "overtaken",
            vec![
                Reply::lost(),
                d1_error("another import has taken over: SQLITE_ERROR"),
            ],
            unclear,
        ),
        (
            "no answer at all",
            vec![Reply::lost(), forbidden()],
            unclear,
        ),
        (
            "an unknown error",
            vec![d1_error("something new"), forbidden()],
            unclear,
        ),
        (
            "an unknown error, rolled back",
            dropped(vec![d1_error("internal error; reference = abc"), ok()]),
            unchanged,
        ),
    ];
    for (name, after, expected) in cases {
        let mut replies = vec![ok(), ok(), ok()];
        replies.extend(after);
        let (code, printed, requests) = Import::start(replies).end().await;
        assert_eq!(code, Some(expected.unwrap_or(1)), "{name}: {printed}");
        let says = |text| printed.contains(text);
        assert_eq!(
            says("imported 1 rows"),
            expected == imported,
            "{name}: {printed}"
        );
        assert_eq!(says(UNCHANGED), expected == unchanged, "{name}: {printed}");
        assert_eq!(says(UNCLEAR), expected == unclear, "{name}: {printed}");
        assert_eq!(holding(&requests, SWAP), 1, "{name}");
        assert_eq!(holding(&requests, ROW), 1, "{name}");
    }

    // SQLite's own refusal needs no question, whatever the cleanup meets.
    let refused = d1_error("no such column: x: SQLITE_ERROR");
    let replies = vec![ok(), ok(), ok(), refused, forbidden()];
    let (code, printed, _) = Import::start(replies).end().await;
    assert_eq!(code, Some(1), "{printed}");
    for part in ["no such column", UNCHANGED, "temporary tables may be left"] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
}

#[tokio::test]
async fn d1_import_checks_its_ownership_and_the_history_as_it_swaps() {
    let overtaken = d1_error("another import has taken over: SQLITE_ERROR");
    let replies = vec![ok(), ok(), ok(), overtaken];
    let (code, printed, requests) = Import::start(replies).end().await;
    assert_eq!(code, Some(1), "{printed}");
    for part in ["another import has taken over", UNCHANGED] {
        assert!(printed.contains(part), "{part}: {printed}");
    }
    // Nothing follows, since the tables are the other import's.
    let (_, _, swap) = requests.last().unwrap();
    let swap: Vec<_> = (swap.as_array().unwrap().iter())
        .map(|statement| statement["sql"].as_str().unwrap())
        .collect();
    let first = |part: &str| swap.iter().position(|sql| sql.contains(part)).unwrap();
    let changes = first("DROP TABLE").min(first(SWAP));
    assert!(first("another import has taken over") < changes, "{swap:?}");
    assert!(
        first("the schema of the database has changed") < changes,
        "{swap:?}"
    );
}

#[tokio::test]
async fn d1_import_stops_cleanly_when_nothing_reads_its_output() {
    // A Ctrl-C ends the whole pipeline, and the reader goes first.
    let mut replies = vec![ok(), ok(), slow(60), ok()];
    replies.extend(cleanup());
    let mut import = Import::start(replies);
    import.wait_until(|import| import.sent(ROW) == 1).await;
    drop((import.child.stdout.take(), import.child.stderr.take()));
    import.signal(libc::SIGINT);
    let (code, _, requests) = import.end().await;
    assert_eq!(code, Some(130));
    assert_eq!(holding(&requests, "abandoned"), 2, "marked, then dropped");

    let mut import = Import::start(vec![ok(), ok(), ok(), slow(2), counted()]);
    import.wait_until(|import| import.sent(SWAP) == 1).await;
    drop((import.child.stdout.take(), import.child.stderr.take()));
    import.signal(libc::SIGINT);
    let (code, _, requests) = import.end().await;
    assert_eq!(code, Some(0));
    assert_eq!(holding(&requests, "count(*)"), 2, "it compares the rows");
}

#[tokio::test]
async fn d1_import_does_not_send_a_refused_swap_again_once_stopped() {
    let rolling = json!({ "error": "App shop has an exclusive operation in progress" });
    let mut replies = vec![ok(), ok(), ok(), Reply::new(409, rolling), ok()];
    replies.extend(cleanup());
    let mut import = Import::start(replies);
    let _printed = import.read_until("waiting up to").await;
    import.signal(libc::SIGINT);
    let (code, _, requests) = import.end().await;
    assert_eq!(code, Some(130));
    assert_eq!(holding(&requests, SWAP), 1);
    assert_eq!(holding(&requests, "abandoned"), 2, "marked, then dropped");
}

#[tokio::test]
async fn d1_import_stops_on_a_signal_unless_the_swap_is_on_its_way() {
    // While SQLite checks the dump, which would take forever.
    let endless =
        "CREATE TABLE files AS WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n)
        SELECT max(n) AS body FROM n;";
    for (signal, code) in [
        (libc::SIGINT, 130),
        (libc::SIGTERM, 143),
        (libc::SIGHUP, 129),
    ] {
        let import = Import::start_with(endless, vec![]);
        import
            .wait_until(|import| import.temporary_files() > 0)
            .await;
        import.signal(signal);
        let (ended, printed, requests) = import.end().await;
        assert_eq!(ended, Some(code), "{printed}");
        assert!(printed.contains("live data is unchanged"), "{printed}");
        assert_eq!(holding(&requests, "CREATE TABLE"), 0);
    }

    // While a batch waits for its answer.
    let mut replies = vec![ok(), ok(), slow(60), ok()];
    replies.extend(cleanup());
    let import = Import::start(replies);
    import.wait_until(|import| import.sent(ROW) == 1).await;
    import.signal(libc::SIGHUP);
    let (code, printed, requests) = import.end().await;
    assert_eq!(code, Some(129), "{printed}");
    assert!(printed.contains(UNCHANGED), "{printed}");
    assert!(!printed.contains("temporary tables"), "{printed}");
    assert_eq!(holding(&requests, SWAP), 0);

    // A terminal that closes sends it twice, which cuts no cleanup short.
    let mut replies = vec![ok(), ok(), slow(60), slow(1)];
    replies.extend(cleanup());
    let import = Import::start(replies);
    import.wait_until(|import| import.sent(ROW) == 1).await;
    import.signal(libc::SIGHUP);
    import
        .wait_until(|import| import.sent("abandoned") == 1)
        .await;
    import.signal(libc::SIGHUP);
    let (code, printed, requests) = import.end().await;
    assert_eq!(code, Some(129), "{printed}");
    assert!(!printed.contains("temporary tables"), "{printed}");
    assert_eq!(holding(&requests, "abandoned"), 2, "marked, then dropped");

    // Nor the wait for the swap.
    let mut import = Import::start(vec![ok(), ok(), ok(), slow(2), counted()]);
    import.wait_until(|import| import.sent(SWAP) == 1).await;
    import.signal(libc::SIGHUP);
    let _printed = import.read_until("waiting to learn").await;
    import.signal(libc::SIGHUP);
    let (code, printed, _) = import.end().await;
    assert_eq!(code, Some(0), "{printed}");

    // As nohup starts it, which a closed terminal must not stop.
    let replies = vec![ok(), ok(), slow(1), ok(), counted()];
    let sql = "CREATE TABLE files (body); INSERT INTO files VALUES ('the only row');";
    let import = Import::start_under(libc::SIG_IGN, sql, replies);
    import.wait_until(|import| import.sent(ROW) == 1).await;
    import.signal(libc::SIGHUP);
    let (code, printed, _) = import.end().await;
    assert_eq!(code, Some(0), "{printed}");

    // Twice, while it cleans up.
    let import = Import::start(vec![ok(), ok(), slow(60), slow(60)]);
    import.wait_until(|import| import.sent(ROW) == 1).await;
    import.signal(libc::SIGINT);
    import
        .wait_until(|import| import.sent("abandoned") == 1)
        .await;
    import.signal(libc::SIGINT);
    let (code, printed, _) = import.end().await;
    assert_eq!(code, Some(130), "{printed}");
    for part in [UNCHANGED, "temporary tables may be left"] {
        assert!(printed.contains(part), "{part}: {printed}");
    }

    // While the swap waits for its answer: once, and the import goes on.
    let import = Import::start(vec![ok(), ok(), ok(), slow(2), counted()]);
    import.wait_until(|import| import.sent(SWAP) == 1).await;
    import.signal(libc::SIGINT);
    let (code, printed, _) = import.end().await;
    assert_eq!(code, Some(0), "{printed}");
    for part in ["waiting to learn", "imported 1 rows"] {
        assert!(printed.contains(part), "{part}: {printed}");
    }

    // And twice, once the first has been noticed.
    let mut import = Import::start(vec![ok(), ok(), ok(), slow(60)]);
    import.wait_until(|import| import.sent(SWAP) == 1).await;
    import.signal(libc::SIGINT);
    let mut printed = import.read_until("waiting to learn").await;
    import.signal(libc::SIGINT);
    let error = tokio::time::timeout(TEST_TIMEOUT, printed.next_line()).await;
    let error = error.unwrap().unwrap().unwrap();
    for part in [UNCLEAR, "temporary tables may be left"] {
        assert!(error.contains(part), "{part}: {error}");
    }
    assert!(!error.contains("unchanged"), "{error}");
    let (code, ..) = import.end().await;
    assert_eq!(code, Some(130));
}

#[tokio::test]
async fn d1_takes_the_socket_flag_then_the_url_then_the_socket_variable() {
    let local = Server::new(vec![Reply::new(200, json!([])), Reply::new(200, json!([]))]);
    let remote = Remote::new(vec![Reply::new(200, json!([]))]).await;
    let socket = local.socket.to_str().unwrap();
    let both = [
        ("ORGANISM_URL", remote.url.as_str()),
        ("ORGANISM_API_TOKEN", TOKEN),
        ("ORGANISM_SOCKET", socket),
    ];
    let output = organismctl(&both, LIST).await;
    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    assert!(
        error.contains("ORGANISM_URL") && error.contains("ORGANISM_SOCKET"),
        "{error}"
    );
    assert!(local.requests().is_empty() && remote.paths().is_empty());

    let output = organismctl(&both, &[LIST, &["--socket", socket]].concat()).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains(socket), "{}", stderr(&output));
    assert_eq!(local.requests().len(), 1);

    // An empty variable is unset.
    let output = organismctl(&[("ORGANISM_URL", ""), ("ORGANISM_SOCKET", socket)], LIST).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(local.requests().len(), 2);
    let output = organismctl(
        &[
            ("ORGANISM_URL", &remote.url),
            ("ORGANISM_API_TOKEN", TOKEN),
            ("ORGANISM_SOCKET", ""),
        ],
        LIST,
    )
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(remote.paths().len(), 1);

    for token in [&[][..], &[("ORGANISM_API_TOKEN", "")]] {
        let env = [&[("ORGANISM_URL", remote.url.as_str())], token].concat();
        let output = organismctl(&env, LIST).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr(&output).contains("ORGANISM_API_TOKEN"),
            "{}",
            stderr(&output)
        );
    }
    assert_eq!(remote.paths().len(), 1);
}

#[tokio::test]
async fn d1_over_tcp_shows_refusals_and_keeps_the_token_to_itself() {
    let elsewhere = Remote::new(vec![]).await;
    let remote = Remote::new(vec![
        Reply::new(401, json!({"error": "unknown API token"})),
        Reply::new(403, json!({"error": "this token lacks operator"})),
    ])
    .await;
    for (status, reason) in [("401", "unknown API token"), ("403", "lacks operator")] {
        let output = organismctl(
            &[("ORGANISM_URL", &remote.url), ("ORGANISM_API_TOKEN", TOKEN)],
            LIST,
        )
        .await;
        assert_eq!(output.status.code(), Some(1));
        let error = stderr(&output);
        assert!(error.contains(status) && error.contains(reason), "{error}");
        assert!(!error.contains(TOKEN), "{error}");
    }

    // A redirect is an answer, not somewhere else to send the token.
    let redirect = Router::new().fallback({
        let to = elsewhere.url.clone();
        move || async move { axum::response::Redirect::temporary(&to) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, redirect).await });
    let output = organismctl(
        &[("ORGANISM_URL", &url), ("ORGANISM_API_TOKEN", TOKEN)],
        LIST,
    )
    .await;
    task.abort();
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("307"), "{}", stderr(&output));
    assert!(elsewhere.paths().is_empty());

    let host = remote.url.trim_start_matches("http://");
    for url in [
        format!("http://user:hunter2@{host}"),
        format!("http://hunter2@{host}"),
        format!("ftp://{host}"),
        format!("{host}?key=hunter2"),
        format!("http://{host}/?key=hunter2"),
        "not a URL hunter2".to_string(),
    ] {
        let output = organismctl(
            &[("ORGANISM_URL", &url), ("ORGANISM_API_TOKEN", TOKEN)],
            LIST,
        )
        .await;
        assert_eq!(output.status.code(), Some(1), "{url}");
        let error = stderr(&output);
        assert!(error.contains("ORGANISM_URL"), "{url}: {error}");
        assert!(
            !error.contains("hunter2") && !error.contains(TOKEN),
            "{error}"
        );
    }
    let output = organismctl(
        &[
            ("ORGANISM_URL", &remote.url),
            ("ORGANISM_API_TOKEN", "bad\ntoken"),
        ],
        LIST,
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(!stderr(&output).contains("bad"), "{}", stderr(&output));
    assert_eq!(remote.paths().len(), 2);
}

/// Writes `cert.pem` and `key.pem` for localhost.
#[cfg(target_os = "linux")]
async fn make_certificate(dir: &std::path::Path) {
    let made = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
        ])
        .args(["-nodes", "-days", "1", "-subj", "/CN=localhost"])
        .args(["-addext", "subjectAltName=DNS:localhost"])
        .args(["-addext", "basicConstraints=critical,CA:FALSE"])
        .args(["-keyout", "key.pem", "-out", "cert.pem"])
        .current_dir(dir)
        .output()
        .await
        .expect("run openssl");
    assert!(made.status.success(), "{}", stderr(&made));
}

// The platform verifier reads SSL_CERT_FILE on Linux alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn d1_runs_over_https() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let dir = tempfile::tempdir().unwrap();
    make_certificate(dir.path()).await;
    // `s_server -HTTP` answers a GET with the file at its path, verbatim.
    let reply = dir.path().join("apps/shop/d1/db/migrations");
    std::fs::create_dir_all(reply.parent().unwrap()).unwrap();
    std::fs::write(&reply, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]").unwrap();
    let mut server = Command::new("openssl")
        .args(["s_server", "-accept", "127.0.0.1:0", "-HTTP"])
        .args(["-cert", "cert.pem", "-key", "key.pem"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("run openssl s_server");
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let port = tokio::time::timeout(TEST_TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(port) = line.strip_prefix("ACCEPT 127.0.0.1:") {
                return port.to_string();
            }
        }
        panic!("openssl s_server named no port");
    })
    .await
    .unwrap();
    // Keep draining, so the server never blocks on its log.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let url = format!("https://localhost:{port}");
    let cert = dir.path().join("cert.pem");
    let env = [
        ("ORGANISM_URL", url.as_str()),
        ("ORGANISM_API_TOKEN", TOKEN),
        ("SSL_CERT_FILE", cert.to_str().unwrap()),
    ];
    let output = organismctl(&env, LIST).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout, b"[]\n");
}

/// What the scripted API does next in a streamed answer.
enum Step {
    Send(Vec<u8>),
    /// Runs once everything before it was handed to the connection.
    Do(Box<dyn FnOnce() + Send>),
    /// Drops the connection mid-answer.
    Cut,
    /// Sends nothing more, and leaves the connection open.
    Hang,
}

fn send(text: impl Into<Vec<u8>>) -> Step {
    Step::Send(text.into())
}

fn streamed(steps: Vec<Step>) -> Reply {
    let body = futures::stream::unfold(steps.into_iter(), |mut steps| async move {
        loop {
            return match steps.next()? {
                Step::Send(bytes) => Some((Ok(bytes), steps)),
                Step::Do(run) => {
                    run();
                    continue;
                }
                Step::Cut => {
                    // Lets what was sent before it arrive.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((Err(std::io::Error::other("cut")), steps))
                }
                Step::Hang => std::future::pending().await,
            };
        }
    });
    Reply {
        stream: Some(Body::from_stream(body)),
        ..Reply::new(200, Value::Null)
    }
}

const HEADER: &str = concat!(
    r#"{"kind":"header","format":1,"class":"Room","uniqueKey":"shop-Room","sqlite":true,"#,
    r#""compatibilityDate":"2026-03-01","compatibilityFlags":[],"workerd":"1.0.0","objects":1}"#,
    "\n"
);
const OBJECT: &str = concat!(
    r#"{"kind":"object","id":"ab","schema":[],"sequence":[]}"#,
    "\n",
    r#"{"kind":"rows","table":"t","columns":["a"],"rows":[[["text","é"]]],"sha256":""}"#,
    "\n",
    r#"{"kind":"objectEnd","id":"ab","rows":1,"keys":0,"alarm":null}"#,
    "\n"
);
const PROGRESS: &str = concat!(
    r#"{"control":"progress","phase":"exporting"#,
    "\u{202e}",
    r#"","objects":1,"bytes":2097152}"#,
    "\n"
);
const STARTED: &str = concat!(r#"{"control":"done","started":true}"#, "\n");

/// The last line of a file that holds `before`, one object and one row.
fn end_of(before: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};

    let digest: String = (Sha256::digest(before).iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(r#"{{"kind":"end","objects":1,"rows":1,"keys":0,"sha256":"{digest}"}}"#) + "\n"
}

/// A whole file.
fn exported() -> String {
    let before = format!("{HEADER}{OBJECT}");
    let end = end_of(before.as_bytes());
    format!("{before}{end}")
}

/// The scripted API behind a socket or a TCP listener, and a directory that
/// `rooms.ndjson` is exported to.
struct Export {
    local: Option<Server>,
    remote: Option<Remote>,
    dir: TempDir,
}

impl Export {
    /// One over each transport.
    async fn both(reply: impl Fn() -> Reply) -> [Self; 2] {
        let dir = || tempfile::tempdir().unwrap();
        [
            Self {
                local: Some(Server::new(vec![reply()])),
                remote: None,
                dir: dir(),
            },
            Self {
                local: None,
                remote: Some(Remote::new(vec![reply()]).await),
                dir: dir(),
            },
        ]
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("rooms.ndjson")
    }

    fn command(&self, flags: &[&str]) -> Command {
        self.command_to(self.out(), flags)
    }

    fn command_to(&self, out: PathBuf, flags: &[&str]) -> Command {
        let mut command = Command::new(ORGANISMCTL);
        command
            .args(["do", "shop", "export", "Room", "--out"])
            .arg(out)
            .args(flags)
            .env_remove("ORGANISM_SOCKET")
            .env_remove("ORGANISM_URL")
            .env_remove("ORGANISM_API_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        if let Some(local) = &self.local {
            command.env("ORGANISM_SOCKET", &local.socket);
        }
        if let Some(remote) = &self.remote {
            command.env("ORGANISM_URL", &remote.url);
            command.env("ORGANISM_API_TOKEN", TOKEN);
        }
        command
    }

    async fn run(&self, flags: &[&str]) -> std::process::Output {
        tokio::time::timeout(TEST_TIMEOUT, self.command(flags).output())
            .await
            .expect("organismctl did not finish within 10 seconds")
            .expect("run organismctl")
    }

    fn requests(&self) -> Vec<(String, String, Value)> {
        let remote = self.remote.as_ref().map(|remote| &remote.api.requests);
        let requests = (self.local.as_ref().map(|local| &local.requests)).or(remote);
        requests.unwrap().lock().unwrap().clone()
    }

    /// Every name in the directory, a temporary file's included.
    fn files(&self) -> Vec<std::ffi::OsString> {
        let entries = std::fs::read_dir(self.dir.path()).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect()
    }
}

#[tokio::test]
async fn an_export_is_written_byte_for_byte_without_control_lines() {
    use std::os::unix::fs::PermissionsExt as _;

    let stream = format!("{PROGRESS}{HEADER}{PROGRESS}{OBJECT}{PROGRESS}");
    let end = exported().split_off(HEADER.len() + OBJECT.len());
    let stream = format!("{stream}{end}{PROGRESS}{STARTED}").into_bytes();
    // Cut within lines, and within a character.
    let steps = || stream.chunks(7).map(send).collect();
    for export in Export::both(|| streamed(steps())).await {
        let output = export.run(&["--worker", "shop/a b"]).await;
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(std::fs::read_to_string(export.out()).unwrap(), exported());
        let mode = std::fs::metadata(export.out()).unwrap().permissions();
        assert_eq!(mode.mode() & 0o7777, 0o600);
        assert_eq!(export.files(), ["rooms.ndjson"]);
        let shown = stderr(&output);
        let progress = shown.matches("exporting\u{fffd}: 1 objects, 2MiB").count();
        assert_eq!(progress, 1, "{shown}");
        assert!(!shown.contains('\u{202e}'), "{shown:?}");
        assert!(!shown.contains(TOKEN), "{shown}");
        assert_eq!(
            export.requests(),
            [(
                "POST".into(),
                "/apps/shop/durable-objects/Room/export?worker=shop%2Fa%20b".into(),
                Value::Null
            )]
        );
    }
}

#[tokio::test]
async fn an_export_says_that_the_app_will_be_down_before_it_asks() {
    let logs = tempfile::tempdir().unwrap();
    let log = logs.path().join("stderr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let reply = || {
        let (log, seen) = (log.clone(), seen.clone());
        let look = move || {
            let text = std::fs::read_to_string(log).unwrap();
            seen.lock().unwrap().push(text);
        };
        streamed(vec![
            Step::Do(Box::new(look)),
            send(exported()),
            send(STARTED),
        ])
    };
    for export in Export::both(reply).await {
        let mut command = export.command(&[]);
        command.stderr(File::create(&log).unwrap());
        let status = tokio::time::timeout(TEST_TIMEOUT, command.status()).await;
        assert!(status.unwrap().unwrap().success());
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for shown in seen.iter() {
        let notice = "App shop will be down while its Room objects are copied.\n";
        assert!(shown.contains(notice), "{shown}");
    }
}

#[tokio::test]
async fn an_export_never_replaces_a_file() {
    let whole = || streamed(vec![send(exported()), send(STARTED)]);
    for export in Export::both(whole).await {
        std::fs::write(export.out(), "mine").unwrap();
        let output = export.run(&[]).await;
        assert_eq!(output.status.code(), Some(1));
        let error = stderr(&output);
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(std::fs::read(export.out()).unwrap(), b"mine");

        std::fs::remove_file(export.out()).unwrap();
        let target = export.dir.path().join("nowhere");
        std::os::unix::fs::symlink(&target, export.out()).unwrap();
        let output = export.run(&[]).await;
        assert_eq!(output.status.code(), Some(1));
        let error = stderr(&output);
        assert!(error.contains("already exists"), "{error}");
        assert!(!target.exists());

        for directory in ["new/", "new/."] {
            let out = export.dir.path().join(directory);
            let output = export.command_to(out, &[]).output().await.unwrap();
            assert_eq!(output.status.code(), Some(1));
            let error = stderr(&output);
            assert!(error.contains("doesn't name a file"), "{error}");
        }
        assert!(export.requests().is_empty());
        assert_eq!(export.files(), ["rooms.ndjson"]);
    }

    let appears = Arc::new(Mutex::new(PathBuf::new()));
    let reply = || {
        let appears = appears.clone();
        let appear = move || std::fs::write(&*appears.lock().unwrap(), "mine").unwrap();
        streamed(vec![
            send(HEADER),
            Step::Do(Box::new(appear)),
            send(&exported()[HEADER.len()..]),
            send(STARTED),
        ])
    };
    for export in Export::both(reply).await {
        *appears.lock().unwrap() = export.out();
        let output = export.run(&[]).await;
        assert_eq!(output.status.code(), Some(1));
        let error = stderr(&output);
        assert!(error.contains("appeared meanwhile"), "{error}");
        assert_eq!(std::fs::read(export.out()).unwrap(), b"mine");
        assert_eq!(export.files(), ["rooms.ndjson"]);
    }
}

#[tokio::test]
async fn an_export_that_fails_leaves_no_file() {
    const CHECK: &str = "check `organismctl app show shop`";
    let whole = exported();
    let before = format!("{HEADER}{OBJECT}");
    let text = |text: String| vec![send(text), send(STARTED)];
    let damaged = |from: &str, to: &str| {
        let changed = whole.replacen(from, to, 1);
        assert_ne!(changed, whole);
        text(changed)
    };
    // A file whose digest is right.
    let sealed = |before: String| {
        let end = end_of(before.as_bytes());
        text(format!("{before}{end}"))
    };
    let control = |line: Value| format!("{line}\n");
    let error = control(json!({
        "control": "error", "message": "table t \u{1b}[2J\u{202e} of ab"
    }));
    let stopped = control(json!({
        "control": "done", "started": false, "startError": "no\u{7} memory"
    }));
    type Case<'a> = (&'a str, Box<dyn Fn() -> Vec<Step> + 'a>, Vec<&'a str>);
    let cases: Vec<Case> = vec![
        (
            "an error",
            Box::new(|| vec![send(before.clone()), send(error.clone()), send(STARTED)]),
            vec!["table t \u{fffd}[2J\u{fffd} of ab; App shop runs again"],
        ),
        (
            "an error, and the App is down",
            Box::new(|| vec![send(error.clone()), send(stopped.clone())]),
            vec!["of ab", "still being started (no\u{fffd} memory)", CHECK],
        ),
        (
            "an error, then nothing",
            Box::new(|| vec![send(error.clone())]),
            vec!["of ab", CHECK],
        ),
        (
            "an error after the end",
            Box::new(|| vec![send(whole.clone()), send(error.clone()), send(STARTED)]),
            vec!["of ab"],
        ),
        (
            "a cut connection",
            Box::new(|| vec![send(before.clone()), Step::Cut]),
            vec!["the connection ended before", CHECK],
        ),
        (
            "an answer that stops within a line",
            Box::new(|| vec![send(&before[..before.len() - 9])]),
            vec!["the connection ended before the export did", CHECK],
        ),
        (
            "an answer without the last control line",
            Box::new(|| vec![send(whole.clone())]),
            vec!["the connection ended before the export did", CHECK],
        ),
        (
            "no end",
            Box::new(|| text(before.clone())),
            vec!["without the end of the file"],
        ),
        (
            "a changed byte",
            Box::new(|| damaged("é", "è")),
            vec!["don't match its digest", CHECK],
        ),
        (
            "a wrong count",
            Box::new(|| damaged(r#""rows":1,"keys":0,"sha"#, r#""rows":2,"keys":0,"sha"#)),
            vec!["holds 1 objects, 1 rows and 0 keys, but says 1, 2 and 0"],
        ),
        (
            "another count in the header",
            Box::new(|| sealed(before.replacen(r#""objects":1"#, r#""objects":2"#, 1))),
            vec!["2 objects in its header"],
        ),
        (
            "an unknown record",
            Box::new(|| sealed(format!("{before}{{\"kind\":\"\u{1b}[2J\"}}\n"))),
            vec!["a line starts with"],
        ),
        (
            "an unknown control line",
            Box::new(|| text(format!("{{\"control\":\"\u{9b}2J\"}}\n{whole}"))),
            vec!["a line can't be read"],
        ),
        (
            "an unknown format",
            Box::new(|| vec![send("{\"kind\":\"header\",\"format\":2}\n"), Step::Hang]),
            vec!["has format 2"],
        ),
        (
            "no header",
            Box::new(|| sealed(OBJECT.into())),
            vec!["a line can't be read"],
        ),
        (
            "bytes after the end",
            Box::new(|| text(format!("{whole}{OBJECT}"))),
            vec!["goes on after its end"],
        ),
        (
            "silence",
            Box::new(|| vec![send(before.clone()), Step::Hang]),
            vec!["sent nothing for 1 seconds", CHECK],
        ),
    ];
    for (name, steps, expected) in cases {
        for export in Export::both(|| streamed(steps())).await {
            let output = export.run(&["--timeout-seconds", "1"]).await;
            let error = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{name}: {error}");
            for expected in &expected {
                assert!(error.contains(expected), "{name}: {error}");
            }
            let acted_on = |c: char| (c.is_control() && c != '\n') || c == '\u{202e}';
            assert!(!error.contains(acted_on), "{name}: {error:?}");
            assert!(export.files().is_empty(), "{name}: {:?}", export.files());
            assert_eq!(export.requests().len(), 1, "{name}");
        }
    }
}

#[tokio::test]
async fn a_refused_or_unanswered_export_leaves_no_file() {
    for (status, reason) in [
        (404, "App shop has no class Room"),
        (409, "Workers a and b each have a class Room"),
        (500, "write the mark"),
    ] {
        let reply = || Reply::new(status, json!({ "error": format!("{reason}\u{9b}") }));
        for export in Export::both(reply).await {
            let output = export.run(&[]).await;
            let error = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{error}");
            assert!(
                error.contains(&status.to_string()) && error.contains(reason),
                "{error}"
            );
            assert!(!error.contains('\u{9b}'), "{error:?}");
            assert!(export.files().is_empty());
        }
    }
    let late = || Reply {
        delay: Duration::from_secs(5),
        ..streamed(vec![])
    };
    for export in Export::both(late).await {
        let output = export.run(&["--timeout-seconds", "1"]).await;
        let error = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert!(
            error.contains("timed out after 1 seconds") && error.contains("app show shop"),
            "{error}"
        );
        assert!(export.files().is_empty());
        assert_eq!(export.requests().len(), 1);
    }
}

#[tokio::test]
async fn an_export_is_kept_when_the_app_does_not_start_again() {
    let why = format!("no memory{}", " at all".repeat(1000));
    let stopped = json!({ "control": "done", "started": false, "startError": why });
    let stopped = format!("{stopped}\n");
    let reply = || streamed(vec![send(exported()), send(stopped.clone())]);
    for export in Export::both(reply).await {
        let output = export.run(&[]).await;
        assert_eq!(output.status.code(), Some(1));
        let error = stderr(&output);
        assert!(
            error.contains("holds the whole export")
                && error.contains("App shop is still being started (no memory at all"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(export.out()).unwrap(), exported());
        assert_eq!(export.files(), ["rooms.ndjson"]);
    }
}

#[tokio::test]
async fn an_interrupted_export_leaves_no_file() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let (sent, mut waiting) = tokio::sync::mpsc::unbounded_channel();
        let reply = || {
            let sent = sent.clone();
            streamed(vec![
                send(HEADER),
                Step::Do(Box::new(move || sent.send(()).unwrap())),
                Step::Hang,
            ])
        };
        for export in Export::both(reply).await {
            let mut command = export.command(&[]);
            // A test run under nohup would have the child ignore SIGHUP.
            // SAFETY: `signal` may be called between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    Ok(())
                });
            }
            let child = command.stderr(Stdio::piped()).spawn().unwrap();
            let pid = child.id().unwrap() as i32;
            let output = tokio::time::timeout(TEST_TIMEOUT, async {
                waiting.recv().await.unwrap();
                assert_eq!(export.files().len(), 1, "the temporary file");
                // SAFETY: the child is not reaped, so the pid is still its own.
                assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
                child.wait_with_output().await.unwrap()
            });
            let output = output.await.expect("organismctl stops when interrupted");
            let error = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{error}");
            assert!(error.contains("interrupted"), "{error}");
            assert!(export.files().is_empty(), "{:?}", export.files());
        }
    }
}

#[tokio::test]
async fn an_export_under_nohup_outlives_its_terminal() {
    let pid = Arc::new(Mutex::new(0));
    let reply = || {
        let pid = pid.clone();
        // SAFETY: the child waits for the rest of the answer, so the pid is its own.
        let hang_up = move || unsafe {
            assert_eq!(libc::kill(*pid.lock().unwrap(), libc::SIGHUP), 0);
        };
        streamed(vec![
            send(HEADER),
            Step::Do(Box::new(hang_up)),
            send(&exported()[HEADER.len()..]),
            send(STARTED),
        ])
    };
    for export in Export::both(reply).await {
        let mut command = export.command(&[]);
        // SAFETY: `signal` may be called between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
        // Held until the pid is stored, so that the answer waits for it.
        let mut child = {
            let mut pid = pid.lock().unwrap();
            let child = command.spawn().unwrap();
            *pid = child.id().unwrap() as i32;
            child
        };
        let status = tokio::time::timeout(TEST_TIMEOUT, child.wait()).await;
        assert!(status.unwrap().unwrap().success());
        assert_eq!(std::fs::read_to_string(export.out()).unwrap(), exported());
    }
}

/// The most bytes of memory that a process has held.
#[cfg(target_os = "linux")]
fn peak_memory(pid: u32) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = line.unwrap().trim().strip_suffix(" kB").unwrap();
    kib.parse::<usize>().unwrap() * 1024
}

// The peak is read from /proc.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_export_does_not_hold_a_long_line_in_memory() {
    const PIECE: usize = 1 << 20;
    const PIECES: usize = 128;
    let start = format!("{HEADER}{{\"kind\":\"rows\",\"rows\":\"");
    let rest = format!("\"}}\n{OBJECT}");
    let end = {
        let mut before = start.clone().into_bytes();
        before.resize(before.len() + PIECES * PIECE, b'x');
        before.extend(rest.bytes());
        end_of(&before)
    };
    let pid = Arc::new(Mutex::new(0));
    let peak = Arc::new(Mutex::new(0));
    let reply = || {
        let (pid, peak) = (pid.clone(), peak.clone());
        let look = move || *peak.lock().unwrap() = peak_memory(*pid.lock().unwrap());
        let mut steps = vec![send(start.clone())];
        steps.extend((0..PIECES).map(|_| send(vec![b'x'; PIECE])));
        steps.extend([
            send(rest.clone()),
            send(end.clone()),
            Step::Do(Box::new(look)),
            send(STARTED),
        ]);
        streamed(steps)
    };
    for export in Export::both(reply).await {
        let child = export.command(&[]).stderr(Stdio::piped()).spawn().unwrap();
        *pid.lock().unwrap() = child.id().unwrap();
        let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
            .await
            .expect("organismctl finishes")
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let length = start.len() + PIECES * PIECE + rest.len() + end.len();
        let written = std::fs::metadata(export.out()).unwrap().len();
        assert_eq!(written, length as u64);
        let peak = std::mem::take(&mut *peak.lock().unwrap());
        assert!(peak > 0 && peak < PIECES * PIECE / 2, "{peak}");
    }
}

/// A whole export of one object, which the copier wrote.
const PLAIN: &str = include_str!("../src/objects/fixtures/plain.ndjson");
const NOT_KNOWN: &str = "it isn't known whether objects were written";
const AGAIN: &str = "run the same import again if the App is held";

fn hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A whole export of an object with a key of 1 MiB for each of mebibytes.
fn large(mebibytes: usize) -> Vec<u8> {
    let lines: Vec<&str> = PLAIN.split_inclusive('\n').collect();
    let mut file = [lines[0], lines[1]].concat().into_bytes();
    let value = "x".repeat(1 << 20);
    for key in 0..mebibytes {
        let entries = format!(r#"[["{key:06}",{{"v":1,"root":"{value}","nodes":[]}}]]"#);
        let sha256 = hex(entries.as_bytes());
        let line = format!(r#"{{"kind":"kv","entries":{entries},"sha256":"{sha256}"}}"#);
        file.extend(line.bytes());
        file.push(b'\n');
    }
    file.extend((lines[3].replace(r#""keys":2"#, &format!(r#""keys":{mebibytes}"#))).bytes());
    let sha256 = hex(&file);
    let end =
        format!(r#"{{"kind":"end","objects":1,"rows":0,"keys":{mebibytes},"sha256":"{sha256}"}}"#);
    file.extend(end.bytes());
    file.push(b'\n');
    file
}

fn control(line: Value) -> String {
    // `json!` sorts the fields, and `control` has to be the first.
    let mut line = line;
    let kind = line.as_object_mut().unwrap().remove("control").unwrap();
    let rest = line.to_string();
    let comma = if rest == "{}" { "" } else { "," };
    format!("{{\"control\":{kind}{comma}{}\n", &rest[1..])
}

fn progress(phase: &str) -> Step {
    let line = json!({
        "control": "progress", "phase": phase, "objects": 40, "objectsDone": 12, "bytes": 1 << 20,
    });
    send(control(line))
}

fn error(message: &str) -> Step {
    send(control(json!({ "control": "error", "message": message })))
}

fn imported() -> Step {
    send(control(
        json!({ "control": "imported", "objects": 40, "rows": 9, "keys": 3, "skipped": 0 }),
    ))
}

fn held() -> Step {
    send(control(
        json!({ "control": "done", "started": false, "held": "an import ended after 12 of 40: no \u{9b}disk" }),
    ))
}

/// An upload that the scripted API received.
struct Taken {
    path: String,
    length: Option<String>,
    bytes: u64,
    sha256: String,
    /// What the command had shown when its request came.
    shown: String,
}

/// How the scripted API reads an upload.
#[derive(Clone, Copy)]
enum Pace {
    Fast,
    /// Waits this long after each MiB.
    Slow(Duration),
    Never,
}

/// The scripted API behind a socket or a TCP listener, and a directory with
/// `rooms.ndjson` to import.
struct ObjectsImport {
    env: Vec<(&'static str, String)>,
    taken: Arc<Mutex<Vec<Taken>>>,
    task: JoinHandle<()>,
    dir: TempDir,
}

impl Drop for ObjectsImport {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ObjectsImport {
    async fn both(reply: impl Fn() -> Reply) -> [Self; 2] {
        Self::both_at(Pace::Fast, reply).await
    }

    /// One over each transport.
    async fn both_at(pace: Pace, reply: impl Fn() -> Reply) -> [Self; 2] {
        [
            Self::new(false, pace, reply()).await,
            Self::new(true, pace, reply()).await,
        ]
    }

    async fn new(remote: bool, pace: Pace, reply: Reply) -> Self {
        // macOS's default temp path can exceed the Unix-socket path limit.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(dir.path().join("rooms.ndjson"), PLAIN).unwrap();
        let taken = Arc::default();
        let reply = Arc::new(Mutex::new(Some(reply)));
        let state = (reply, Arc::clone(&taken), dir.path().join("log"), pace);
        let router = Router::new().fallback(take).with_state(state);
        let (env, task) = if remote {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let serve = async move { axum::serve(listener, router).await.unwrap() };
            (at_url(url), tokio::spawn(serve))
        } else {
            let socket = dir.path().join("api.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let serve = async move { axum::serve(listener, router).await.unwrap() };
            (at_socket(&socket), tokio::spawn(serve))
        };
        Self {
            env,
            taken,
            task,
            dir,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        do_command(self.dir.path(), &self.env, args)
    }

    /// Imports `rooms.ndjson`.
    async fn run(&self, flags: &[&str]) -> Ran {
        let args = [&["import", "Room", "rooms.ndjson"], flags].concat();
        run(self.command(&args), self.dir.path()).await
    }

    fn requests(&self) -> Vec<String> {
        let taken = self.taken.lock().unwrap();
        taken.iter().map(|taken| taken.path.clone()).collect()
    }
}

fn at_url(url: String) -> Vec<(&'static str, String)> {
    vec![("ORGANISM_URL", url), ("ORGANISM_API_TOKEN", TOKEN.into())]
}

fn at_socket(socket: &std::path::Path) -> Vec<(&'static str, String)> {
    vec![("ORGANISM_SOCKET", socket.to_str().unwrap().into())]
}

/// `organismctl do shop` in `dir`, which shows its errors in `log` there.
fn do_command(dir: &std::path::Path, env: &[(&str, String)], args: &[&str]) -> Command {
    let mut command = Command::new(ORGANISMCTL);
    command
        .args(["do", "shop"])
        .args(args)
        .current_dir(dir)
        .env_remove("ORGANISM_SOCKET")
        .env_remove("ORGANISM_URL")
        .env_remove("ORGANISM_API_TOKEN")
        .envs(env.iter().map(|(name, value)| (name, value)))
        .env("http_proxy", "http://127.0.0.1:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::create(dir.join("log")).unwrap())
        .kill_on_drop(true);
    command
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run(mut command: Command, dir: &std::path::Path) -> Ran {
    let child = command.spawn().unwrap();
    finish(child, dir).await
}

async fn finish(child: tokio::process::Child, dir: &std::path::Path) -> Ran {
    let output = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output())
        .await
        .expect("organismctl finishes")
        .unwrap();
    let ran = Ran {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: std::fs::read_to_string(dir.join("log")).unwrap(),
    };
    for text in [&ran.stdout, &ran.stderr] {
        let acted_on = |c: char| (c.is_control() && c != '\n') || c == '\u{202e}';
        assert!(!text.contains(acted_on), "{text:?}");
        assert!(!text.contains(TOKEN), "{text}");
    }
    ran
}

type Script = (
    Arc<Mutex<Option<Reply>>>,
    Arc<Mutex<Vec<Taken>>>,
    PathBuf,
    Pace,
);

async fn take(State((reply, taken, log, pace)): State<Script>, request: Request) -> Response {
    use futures::StreamExt as _;
    use sha2::{Digest as _, Sha256};

    let shown = std::fs::read_to_string(log).unwrap();
    let path = request.uri().to_string();
    assert_eq!(request.method(), "POST");
    let length = (request.headers().get("content-length"))
        .map(|length| length.to_str().unwrap().to_string());
    if let Pace::Never = pace {
        std::future::pending::<()>().await;
    }
    let (mut bytes, mut digest) = (0, Sha256::new());
    let mut body = request.into_body().into_data_stream();
    while let Some(chunk) = body.next().await {
        // The command left.
        let Ok(chunk) = chunk else {
            std::future::pending().await
        };
        digest.update(&chunk);
        let before = bytes >> 20;
        bytes += chunk.len() as u64;
        if let Pace::Slow(wait) = pace
            && bytes >> 20 > before
        {
            tokio::time::sleep(wait).await;
        }
    }
    taken.lock().unwrap().push(Taken {
        path,
        length,
        bytes,
        sha256: (digest.finalize().iter())
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        shown,
    });
    let reply = reply.lock().unwrap().take().expect("one request");
    tokio::time::sleep(reply.delay).await;
    match reply.stream {
        Some(body) => (reply.status, body).into_response(),
        None => (reply.status, Json(reply.body)).into_response(),
    }
}

#[tokio::test]
async fn an_import_sends_the_names_and_then_the_file() {
    let reply = || streamed(vec![imported(), send(STARTED)]);
    for import in ObjectsImport::both(reply).await {
        let names = import.dir.path().join("names");
        std::fs::write(&names, "lobby\n\n\"two\\nlines\"\n").unwrap();
        let flags = ["--worker", "shop/a b", "--names", "names"];
        let ran = import
            .run(&[&flags[..], &["--skip-unnamed", "--replace"]].concat())
            .await;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert_eq!(ran.stdout, "Imported 40 Room objects into App shop\n");
        let sent = [
            "{\"control\":\"name\",\"name\":\"lobby\"}\n",
            "{\"control\":\"name\",\"name\":\"two\\nlines\"}\n",
            PLAIN,
        ]
        .concat();
        let taken = import.taken.lock().unwrap();
        let [taken] = &taken[..] else {
            panic!("one request");
        };
        assert_eq!(
            taken.path,
            "/apps/shop/durable-objects/Room/import\
             ?worker=shop%2Fa%20b&names=true&replace=true&skipUnnamed=true"
        );
        assert_eq!(taken.sha256, hex(sent.as_bytes()));
        assert_eq!(taken.length, Some(sent.len().to_string()));
        for notice in [
            "App shop will be down while its Room objects are written.",
            "can't be brought back",
        ] {
            assert!(taken.shown.contains(notice), "{}", taken.shown);
        }
    }
}

#[tokio::test]
async fn an_import_without_options_asks_for_none() {
    let reply = || streamed(vec![imported(), send(STARTED)]);
    for import in ObjectsImport::both(reply).await {
        let ran = import.run(&[]).await;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert!(!ran.stderr.contains("brought back"), "{}", ran.stderr);
        assert_eq!(
            import.requests(),
            ["/apps/shop/durable-objects/Room/import"]
        );
        let taken = import.taken.lock().unwrap();
        assert_eq!(taken[0].sha256, hex(PLAIN.as_bytes()));
    }
}

#[tokio::test]
async fn each_end_of_an_import_is_told_apart() {
    const NOTHING: &str = "nothing was written; App shop starts again, unless an earlier import \
                           holds it; check `organismctl app show shop`, and run the same import";
    const FINISHES: &str = "organismd finishes the import without this command, unless it had \
                            not yet begun to write; check `organismctl app show shop`";
    let refusal = |id: &str, message: &str| {
        send(control(json!({
            "control": "refusal", "reason": "holdsData", "id": id, "name": "lobby", "message": message,
        })))
    };
    type Case = (&'static str, Box<dyn Fn() -> Vec<Step>>, Vec<&'static str>);
    let cases: Vec<Case> = vec![
        (
            "imported, but not started",
            Box::new(|| {
                let done =
                    json!({ "control": "done", "started": false, "startError": "no memory" });
                vec![imported(), send(control(done))]
            }),
            vec![
                "all 40 Room objects were imported, but App shop is still being started (no memory)",
            ],
        ),
        (
            "an error and then the objects",
            Box::new(|| {
                let done = json!({ "control": "done", "started": false });
                vec![error("no disk"), imported(), send(control(done))]
            }),
            vec!["no disk\n", "all 40 Room objects were imported"],
        ),
        (
            "refusals",
            Box::new(move || {
                vec![
                    refusal("ab\u{202e}", "it holds data"),
                    refusal("cd", "object cd (lobby) holds data"),
                    send(STARTED),
                ]
            }),
            vec![
                "\"lobby\": object ab\u{fffd}: it holds data\nobject cd (lobby) holds data\n",
                "refused for the 2 reasons above; nothing was written; App shop runs again",
            ],
        ),
        (
            "an error before the first write",
            Box::new(|| {
                vec![
                    progress("inspecting"),
                    error("the disk is full"),
                    send(STARTED),
                ]
            }),
            vec!["the disk is full; nothing was written; App shop runs again"],
        ),
        (
            "an error after the first write",
            Box::new(|| vec![progress("writing"), error("no disk"), held()]),
            vec![
                "writing: 12 of 40 objects, 1MiB",
                "no disk; App shop stays stopped: an import ended after 12 of 40: no \u{fffd}disk",
                "(`organismctl do --timeout-seconds 1 shop import Room rooms.ndjson --worker='a b' \
                 --replace`)",
                "(`organismctl do --timeout-seconds 1 shop discard`)",
            ],
        ),
        (
            "a cut before the first write",
            Box::new(|| vec![progress("inspecting"), Step::Cut]),
            vec!["the connection ended", NOT_KNOWN, AGAIN],
        ),
        (
            "an end before the first write",
            Box::new(|| vec![progress("inspecting")]),
            vec!["the connection ended before the answer did", NOTHING],
        ),
        (
            "a cut after the first write",
            Box::new(|| vec![progress("writing"), progress("finishing"), Step::Cut]),
            vec!["the connection ended", FINISHES, AGAIN],
        ),
        (
            "a cut after an error that came after the first write",
            Box::new(|| vec![progress("writing"), error("no disk"), Step::Cut]),
            vec![
                "organismd reported: no disk; check `organismctl app show shop`",
                AGAIN,
            ],
        ),
        (
            "a cut after an error that came before the first write",
            Box::new(|| vec![progress("inspecting"), error("no disk"), Step::Cut]),
            vec!["organismd reported: no disk; it isn't known"],
        ),
        (
            "silence after an error",
            Box::new(|| vec![error("no disk"), Step::Hang]),
            vec!["organismd reported: no disk; it isn't known"],
        ),
        (
            "silence before the first write",
            Box::new(|| vec![progress("inspecting"), Step::Hang]),
            vec!["sent nothing for 1 seconds", NOT_KNOWN, AGAIN],
        ),
        (
            "silence after the first write",
            Box::new(|| vec![progress("writing"), Step::Hang]),
            vec!["sent nothing for 1 seconds", FINISHES, AGAIN],
        ),
        (
            "an unknown line",
            Box::new(|| vec![send("{\"control\":\"\u{9b}2J\"}\n"), Step::Hang]),
            vec!["organismd's answer can't be read", NOT_KNOWN],
        ),
        (
            "a line of a file",
            Box::new(|| vec![send(HEADER), Step::Hang]),
            vec!["a line is no control line", NOT_KNOWN],
        ),
        (
            "no word of an import",
            Box::new(|| vec![send(STARTED)]),
            vec![
                "without saying that it imported anything",
                "App shop runs again",
            ],
        ),
    ];
    for (name, steps, expected) in cases {
        for import in ObjectsImport::both(|| streamed(steps())).await {
            let ran = import
                .run(&["--timeout-seconds", "1", "--worker", "a b", "--replace"])
                .await;
            assert_eq!(ran.code, Some(1), "{name}: {}", ran.stderr);
            assert_eq!(ran.stdout, "", "{name}");
            for expected in &expected {
                assert!(ran.stderr.contains(expected), "{name}: {}", ran.stderr);
            }
            assert_eq!(import.requests().len(), 1, "{name}");
        }
    }
}

#[tokio::test]
async fn a_held_apps_commands_can_be_pasted() {
    let reply = streamed(vec![progress("writing"), held()]);
    let import = ObjectsImport::new(false, Pace::Fast, reply).await;
    std::fs::write(import.dir.path().join("-rooms"), PLAIN).unwrap();
    let args = ["--socket", "api.sock", "import", "Room", "--", "-rooms"];
    let mut command = import.command(&args);
    command.env_remove("ORGANISM_SOCKET");
    let ran = run(command, import.dir.path()).await;
    for expected in [
        "`organismctl do --socket api.sock shop import Room ./-rooms`",
        "`organismctl do --socket api.sock shop discard`",
    ] {
        assert!(ran.stderr.contains(expected), "{}", ran.stderr);
    }
}

#[tokio::test]
async fn a_refused_or_unanswered_import_says_why() {
    for status in [400, 403, 404, 408, 409, 411, 500, 503, 507] {
        let reply = || Reply::new(status, json!({ "error": "not now\u{9b}" }));
        for import in ObjectsImport::both(reply).await {
            let ran = import.run(&[]).await;
            assert_eq!(ran.code, Some(1), "{}", ran.stderr);
            let told = [&status.to_string(), "not now"];
            assert!(
                told.iter().all(|told| ran.stderr.contains(told)),
                "{}",
                ran.stderr
            );
        }
    }
    let late = || Reply {
        delay: Duration::from_secs(5),
        ..streamed(vec![])
    };
    for import in ObjectsImport::both(late).await {
        let ran = import.run(&["--timeout-seconds", "1"]).await;
        assert_eq!(ran.code, Some(1), "{}", ran.stderr);
        for expected in ["timed out after 1 seconds", NOT_KNOWN, AGAIN] {
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        }
    }
}

#[tokio::test]
async fn a_check_reports_and_says_what_it_left_out() {
    let plan = |may_hold_data: u64| {
        send(control(json!({
            "control": "plan", "objects": 40, "rows": 9, "keys": 3, "bytes": 1, "overdueAlarms": 2,
            "mayHoldData": may_hold_data, "notices": ["the date differs\u{9b}"],
        })))
    };
    let refusal = || {
        send(control(json!({
            "control": "refusal", "reason": "unknownName", "name": "hall", "message": "no such object",
        })))
    };
    type Case<'a> = (&'a [&'a str], Box<dyn Fn() -> Vec<Step> + 'a>, i32, &'a str);
    let cases: Vec<Case> = vec![
        (&[], Box::new(|| vec![plan(0), send(STARTED)]), 0, ""),
        (
            &[],
            Box::new(|| vec![plan(3), send(STARTED)]),
            1,
            "the import is refused if any of those objects holds data",
        ),
        (
            &["--replace"],
            Box::new(|| vec![plan(3), send(STARTED)]),
            0,
            "",
        ),
        (
            &["--replace"],
            Box::new(|| vec![plan(0), refusal(), send(STARTED)]),
            1,
            "\"hall\": no such object\n",
        ),
        (
            &[],
            Box::new(|| vec![plan(0), refusal(), send(STARTED)]),
            1,
            "the import would fail: refused for the reason above",
        ),
        (
            &[],
            Box::new(|| vec![plan(0), error("2000 refusals"), send(STARTED)]),
            1,
            "the import would fail: 2000 refusals",
        ),
        (
            &[],
            Box::new(|| vec![plan(0), Step::Cut]),
            1,
            "nothing was written, and App shop was left as it is",
        ),
    ];
    for (flags, steps, code, expected) in cases {
        for import in ObjectsImport::both(|| streamed(steps())).await {
            let ran = import.run(&[flags, &["--check"]].concat()).await;
            assert_eq!(ran.code, Some(code), "{}", ran.stderr);
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
            for silent in ["will be down", "brought back"] {
                assert!(!ran.stderr.contains(silent), "{}", ran.stderr);
            }
            for expected in [
                "To import: 40 objects with 9 rows and 3 keys, 1MiB\n",
                "Alarms that are overdue, and run when the App starts: 2\n",
                "Notice: the date differs\u{fffd}\n",
                "Not checked without stopping App shop: whether those objects hold data, and \
                 whether its SQL and values are accepted. The import checks both before it writes.\n",
            ] {
                assert!(ran.stdout.contains(expected), "{}", ran.stdout);
            }
            let path = &import.requests()[0];
            assert!(path.ends_with("check=true"), "{path}");
        }
    }
}

#[tokio::test]
async fn a_file_that_cannot_be_imported_is_refused_before_any_request() {
    let import = ObjectsImport::new(false, Pace::Fast, streamed(vec![])).await;
    let write =
        |name: &str, text: &[u8]| std::fs::write(import.dir.path().join(name), text).unwrap();
    write("damaged", PLAIN.replace("first", "worst").as_bytes());
    write("cut", &PLAIN.as_bytes()[..PLAIN.len() - 9]);
    write(
        "unknown",
        PLAIN.replace("\"format\":1", "\"format\":2").as_bytes(),
    );
    write("escape", b"{\"kind\":\"\x1b[2J\"}\n");
    write("empty", b"");
    write("good", PLAIN.as_bytes());
    write("twice", b"lobby\nhall\nlobby\n");
    write("bad", b"lobby\n\"hall\n");
    write("blank", b"\n\n");
    std::fs::create_dir(import.dir.path().join("directory")).unwrap();
    let pipe = import.dir.path().join("pipe");
    let made = Command::new("mkfifo").arg(&pipe).status().await.unwrap();
    assert!(made.success());
    for (args, expected) in [
        (
            &["damaged"][..],
            "damaged: the file can't be imported: line 3",
        ),
        (&["cut"], "cut: the file can't be imported"),
        (&["unknown"], "has format 2"),
        (&["escape"], "the file can't be imported"),
        (&["empty"], "it is empty"),
        (&["missing"], "open missing: No such file"),
        (&["directory"], "directory is no regular file"),
        (&["pipe"], "pipe is no regular file"),
        (
            &["good", "--names", "twice"],
            "names in twice: line 3 repeats a name",
        ),
        (
            &["good", "--names", "bad"],
            "names in bad: line 2 starts with a double quote",
        ),
        (&["good", "--names", "blank"], "blank holds no names"),
        (
            &["good", "--names", "missing"],
            "open missing: No such file",
        ),
        (&["good", "--names", "pipe"], "pipe is no regular file"),
        (
            &["good", "--names", "directory"],
            "directory is no regular file",
        ),
    ] {
        let command = import.command(&[&["import", "Room"], args].concat());
        let ran = run(command, import.dir.path()).await;
        assert_eq!(ran.code, Some(1), "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.contains(expected), "{args:?}: {}", ran.stderr);
        assert!(!ran.stderr.contains("will be down"), "{}", ran.stderr);
    }
    // Without names, every object keeps its ID.
    let ran = import.run(&["--skip-unnamed"]).await;
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(import.requests().is_empty());
}

/// Answers each connection after the first bytes of its request, and closes it.
async fn refuse<S>(mut stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
    let body = r#"{"error":"App shop is busy"}"#;
    let head = format!(
        "HTTP/1.1 409 Conflict\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn a_refusal_is_shown_though_the_upload_was_cut() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(dir.path().join("rooms.ndjson"), large(2)).unwrap();
    let socket = dir.path().join("api.sock");
    let local = UnixListener::bind(&socket).unwrap();
    let remote = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", remote.local_addr().unwrap());
    let servers = [
        tokio::spawn(async move {
            loop {
                refuse(local.accept().await.unwrap().0).await;
            }
        }),
        tokio::spawn(async move {
            loop {
                refuse(remote.accept().await.unwrap().0).await;
            }
        }),
    ];
    for env in [at_socket(&socket), at_url(url)] {
        // The write may fail at any moment around the answer.
        for _ in 0..20 {
            let command = do_command(dir.path(), &env, &["import", "Room", "rooms.ndjson"]);
            let ran = run(command, dir.path()).await;
            assert_eq!(ran.code, Some(1), "{}", ran.stderr);
            assert!(
                ran.stderr.contains("organismd answered 409 Conflict")
                    && ran.stderr.contains("App shop is busy"),
                "{}",
                ran.stderr
            );
        }
    }
    servers.iter().for_each(JoinHandle::abort);
}

#[tokio::test]
async fn a_slow_upload_outlasts_the_idle_limit_while_bytes_flow() {
    let file = large(48);
    let pace = Pace::Slow(Duration::from_millis(100));
    for import in ObjectsImport::both_at(pace, || streamed(vec![imported(), send(STARTED)])).await {
        std::fs::write(import.dir.path().join("rooms.ndjson"), &file).unwrap();
        let started = std::time::Instant::now();
        let ran = import.run(&["--timeout-seconds", "2"]).await;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert!(started.elapsed() > Duration::from_secs(4));
        assert_eq!(import.taken.lock().unwrap()[0].bytes, file.len() as u64);
    }
    for import in ObjectsImport::both_at(Pace::Never, || streamed(vec![])).await {
        std::fs::write(import.dir.path().join("rooms.ndjson"), &file).unwrap();
        let ran = import.run(&["--timeout-seconds", "1"]).await;
        assert_eq!(ran.code, Some(1), "{}", ran.stderr);
        for expected in [
            "timed out after 1 seconds",
            "nothing was written, and App shop was left as it is",
        ] {
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        }
    }
}

// The peak is read from /proc.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_import_does_not_hold_the_file_in_memory() {
    let file = large(200);
    let sha256 = hex(&file);
    let pid = Arc::new(Mutex::new(0));
    let peak = Arc::new(Mutex::new(0));
    let reply = || {
        let (pid, peak) = (pid.clone(), peak.clone());
        let look = move || *peak.lock().unwrap() = peak_memory(*pid.lock().unwrap());
        streamed(vec![imported(), Step::Do(Box::new(look)), send(STARTED)])
    };
    for import in ObjectsImport::both(reply).await {
        std::fs::write(import.dir.path().join("rooms.ndjson"), &file).unwrap();
        let mut command = import.command(&["import", "Room", "rooms.ndjson"]);
        let child = command.spawn().unwrap();
        *pid.lock().unwrap() = child.id().unwrap();
        let ran = finish(child, import.dir.path()).await;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert_eq!(import.taken.lock().unwrap()[0].sha256, sha256);
        let peak = std::mem::take(&mut *peak.lock().unwrap());
        assert!(peak > 0 && peak < 64 << 20, "{peak}");
    }
}

#[tokio::test]
async fn an_interrupted_import_says_what_becomes_of_it() {
    let cancels = "interrupted; organismd cancels the import, and App shop starts again, unless it \
                   had just begun to write";
    let finishes = "interrupted; organismd finishes the import without this command, unless it \
                    had not yet begun to write; check `organismctl app show shop`";
    let left = "interrupted; nothing was written, and App shop was left as it is";
    for (signal, pace, phase, expected) in [
        (libc::SIGINT, Pace::Never, "uploading", left),
        (libc::SIGINT, Pace::Fast, "inspecting", cancels),
        (libc::SIGTERM, Pace::Fast, "inspecting", cancels),
        (libc::SIGHUP, Pace::Fast, "inspecting", cancels),
        (libc::SIGINT, Pace::Fast, "writing", finishes),
        (libc::SIGTERM, Pace::Fast, "writing", finishes),
        (libc::SIGHUP, Pace::Fast, "writing", finishes),
    ] {
        let reply = || streamed(vec![progress(phase), Step::Hang]);
        for import in ObjectsImport::both_at(pace, reply).await {
            if let Pace::Never = pace {
                std::fs::write(import.dir.path().join("rooms.ndjson"), large(48)).unwrap();
            }
            let mut command = import.command(&["import", "Room", "rooms.ndjson"]);
            // A test run under nohup would have the child ignore SIGHUP.
            // SAFETY: `signal` may be called between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    Ok(())
                });
            }
            let child = command.spawn().unwrap();
            let pid = child.id().unwrap() as i32;
            let log = import.dir.path().join("log");
            let shown = async {
                while !std::fs::read_to_string(&log)
                    .unwrap()
                    .contains(&format!("{phase}: "))
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            (tokio::time::timeout(Duration::from_secs(60), shown).await)
                .expect("the phase is shown");
            // SAFETY: the child is not reaped, so the pid is still its own.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            let ran = finish(child, import.dir.path()).await;
            assert_eq!(ran.code, Some(1), "{}", ran.stderr);
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        }
    }
}

// The platform verifier reads SSL_CERT_FILE on Linux alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_import_runs_over_https() {
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};

    let reply = streamed(vec![imported(), send(STARTED)]);
    let import = ObjectsImport::new(true, Pace::Fast, reply).await;
    let dir = import.dir.path();
    make_certificate(dir).await;
    let certificate = CertificateDer::from_pem_file(dir.join("cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let plain = import.env[0].1.trim_start_matches("http://").to_string();
    let proxy = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            // A client that doesn't trust the certificate hangs up.
            let Ok(mut stream) = tls.accept(stream).await else {
                continue;
            };
            let mut api = tokio::net::TcpStream::connect(&plain).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut api).await;
        }
    });
    let args = ["import", "Room", "rooms.ndjson"];
    // Behind a path, as a proxy may have it.
    let mut env = at_url(format!("{url}/organism/"));
    let ran = run(do_command(dir, &env, &args), dir).await;
    assert_eq!(ran.code, Some(1));
    assert!(
        ran.stderr.contains("connect to organismd at https://"),
        "{}",
        ran.stderr
    );
    env.push((
        "SSL_CERT_FILE",
        dir.join("cert.pem").to_str().unwrap().into(),
    ));
    let ran = run(do_command(dir, &env, &args), dir).await;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        import.taken.lock().unwrap()[0].sha256,
        hex(PLAIN.as_bytes())
    );
    assert_eq!(
        import.requests(),
        ["/organism/apps/shop/durable-objects/Room/import"]
    );
    proxy.abort();
}

#[tokio::test]
async fn an_import_interrupted_before_any_answer_claims_nothing() {
    let late = || Reply {
        delay: Duration::from_secs(60),
        ..streamed(vec![])
    };
    for import in ObjectsImport::both(late).await {
        let mut command = import.command(&["import", "Room", "rooms.ndjson"]);
        let child = command.spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        let taken = async {
            while import.requests().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        (tokio::time::timeout(TEST_TIMEOUT, taken).await).expect("the file is sent");
        // SAFETY: the child is not reaped, so the pid is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        let ran = finish(child, import.dir.path()).await;
        assert_eq!(ran.code, Some(1), "{}", ran.stderr);
        for expected in ["interrupted; ", NOT_KNOWN, AGAIN] {
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
        }
    }
}

#[tokio::test]
async fn a_file_that_changes_while_it_is_sent_never_arrives_whole() {
    use std::os::unix::fs::FileExt as _;

    let whole = large(48);
    let pace = Pace::Slow(Duration::from_millis(50));
    for shrink in [false, true] {
        for import in
            ObjectsImport::both_at(pace, || streamed(vec![imported(), send(STARTED)])).await
        {
            let path = import.dir.path().join("rooms.ndjson");
            std::fs::write(&path, &whole).unwrap();
            let child = (import.command(&["import", "Room", "rooms.ndjson"]).spawn()).unwrap();
            let log = import.dir.path().join("log");
            let sending = async {
                while !std::fs::read_to_string(&log)
                    .unwrap()
                    .contains("uploading: ")
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            (tokio::time::timeout(Duration::from_secs(60), sending).await).expect("it is sent");
            let file = File::options().write(true).open(&path).unwrap();
            if shrink {
                file.set_len(whole.len() as u64 - 9).unwrap();
            } else {
                file.write_all_at(b"y", whole.len() as u64 / 2).unwrap();
            }
            let ran = finish(child, import.dir.path()).await;
            assert_eq!(ran.code, Some(1), "{}", ran.stderr);
            for expected in [
                "rooms.ndjson changed while it was sent",
                "nothing was written, and App shop was left as it is",
            ] {
                assert!(ran.stderr.contains(expected), "{}", ran.stderr);
            }
            // The scripted API notes an upload once it has all of it.
            assert!(import.requests().is_empty());
        }
    }
}

#[tokio::test]
async fn a_discard_says_what_stays() {
    let discarded = || {
        send(control(
            json!({ "control": "discarded", "emptied": 1, "whole": 12 }),
        ))
    };
    let stopped = || send(control(json!({ "control": "done", "started": false })));
    const CHECK: &str = "check `organismctl app show shop`, and discard again if the App is held";
    type Case<'a> = (Box<dyn Fn() -> Vec<Step> + 'a>, i32, &'a str);
    let cases: Vec<Case> = vec![
        (
            Box::new(|| vec![discarded(), send(STARTED)]),
            0,
            "may be empty",
        ),
        (
            Box::new(|| vec![discarded(), stopped()]),
            1,
            "the import was discarded, but App shop is still being started",
        ),
        (
            Box::new(|| vec![error("no disk"), held()]),
            1,
            "Run `organismctl do --timeout-seconds 1 shop discard` again",
        ),
        (
            Box::new(|| vec![error("no import\u{9b}"), send(STARTED)]),
            1,
            "no import\u{fffd}; App shop runs again",
        ),
        (
            Box::new(|| vec![send(STARTED)]),
            1,
            "without saying that it discarded anything",
        ),
        (Box::new(|| vec![progress("opening"), Step::Cut]), 1, CHECK),
        (Box::new(|| vec![Step::Hang]), 1, CHECK),
        (
            Box::new(|| vec![error("no disk"), Step::Cut]),
            1,
            "organismd reported: no disk; check",
        ),
    ];
    for (steps, code, expected) in cases {
        for import in ObjectsImport::both(|| streamed(steps())).await {
            let command = import.command(&["discard", "--timeout-seconds", "1"]);
            let ran = run(command, import.dir.path()).await;
            assert_eq!(ran.code, Some(code), "{}", ran.stderr);
            assert!(ran.stderr.contains(expected), "{}", ran.stderr);
            let said = "Discarded the import into App shop: 1 half-written objects were emptied, \
                        and 12 whole ones stay\n";
            assert_eq!(ran.stdout, if code == 0 { said } else { "" });
            assert_eq!(import.requests(), ["/apps/shop/durable-objects/discard"]);
            assert_eq!(import.taken.lock().unwrap()[0].bytes, 0);
        }
    }
    for import in
        ObjectsImport::both(|| Reply::new(409, json!({ "error": "no import to discard" }))).await
    {
        let ran = run(import.command(&["discard"]), import.dir.path()).await;
        assert_eq!(ran.code, Some(1));
        assert!(
            ran.stderr.contains("no import to discard"),
            "{}",
            ran.stderr
        );
    }
}
