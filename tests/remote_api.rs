//! The TCP API's bearer token, and celld operator commands run against an
//! App by name.

mod harness;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Output;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{Daemon, DaemonConfig, Harness, TestBucket, process_alive, wait_until};
use serde_json::{Value, json};

const NODE_TIMEOUT: Duration = Duration::from_secs(60);
const TOKEN: &str = "a-test-token-that-is-long-enough";
/// The `id` of the KV namespace the test Worker binds.
const NAMESPACE: &str = "values";
/// Well inside `celld kv`'s own 60 s request timeout, so a command that
/// stops this fast was stopped by organismd.
const KILL_TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn the_tcp_api_requires_the_bearer_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );

    let (status, body) = daemon.remote_request("GET", "/status", None, None);
    assert_eq!(status, 401, "{body}");
    let (status, body) = daemon.remote_request("GET", "/status", Some("wrong"), None);
    assert_eq!(status, 401, "{body}");
    let almost = &TOKEN[..TOKEN.len() - 1];
    let (status, body) = daemon.remote_request("GET", "/status", Some(almost), None);
    assert_eq!(status, 401, "{body}");
    // A refused request changes nothing.
    let app = json!({ "name": "shop", "hosts": ["shop.test"] });
    let (status, _) = daemon.remote_request("POST", "/apps", Some("wrong"), Some(app.clone()));
    assert_eq!(status, 401);
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);

    let (status, body) = daemon.remote_request("GET", "/status", Some(TOKEN), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["apps"], json!([]));
    // The Organism's id is 32 hex digits, the same on either listener.
    let id = body["id"]
        .as_str()
        .expect("status reports the Organism's id");
    assert!(
        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{id}"
    );
    assert_eq!(daemon.request("GET", "/status", None).1["id"], id);
    let (status, body) = daemon.remote_request("POST", "/apps", Some(TOKEN), Some(app));
    assert_eq!(status, 201, "{body}");

    // The Unix socket stays unauthenticated.
    let (status, body) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{body}");
}

#[test]
fn refuses_to_serve_tcp_without_a_token() {
    let harness = Harness::start();
    let bucket = harness.bucket();

    let output = harness.daemon_refusal(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("set ORGANISM_API_TOKEN"), "{stderr}");
}

#[test]
fn operator_commands_run_against_the_apps_fleet() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    serving_app(&harness, &bucket, &daemon, "shop");

    let diagnosed = daemon.organismctl(&["celld", "shop", "--", "diagnose", "--json"]);
    let stdout = String::from_utf8_lossy(&diagnosed.stdout);
    let checks: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{diagnosed:?}")))
        .collect();
    assert!(!checks.is_empty(), "{diagnosed:?}");
    assert!(
        checks
            .iter()
            .all(|check| check["verdict"].is_string() && check["check"].is_string()),
        "{stdout}"
    );
    // diagnose's exit code summarizes its verdicts, and reaches the caller
    // unchanged. It is checked against this run's own verdicts rather than a
    // second diagnose, whose peer probes may time out differently under load.
    let failed = checks.iter().any(|check| check["verdict"] == "fail");
    assert_eq!(diagnosed.status.success(), !failed, "{diagnosed:?}");

    let put = daemon.organismctl(&[
        "celld", "shop", "--", "kv", "put", NAMESPACE, "greeting", "hi there",
    ]);
    assert!(put.status.success(), "{put:?}");
    let got = daemon.organismctl(&["celld", "shop", "--", "kv", "get", NAMESPACE, "greeting"]);
    assert!(got.status.success(), "{got:?}");
    assert_eq!(String::from_utf8_lossy(&got.stdout), "hi there");

    // The value landed in the App's own Fleet: celld run by hand against
    // `<bucket>/shop` reads it back.
    let direct = direct_celld(
        &harness,
        &bucket,
        "shop",
        &["kv", "get", NAMESPACE, "greeting"],
    );
    assert!(direct.status.success(), "{direct:?}");
    assert_eq!(String::from_utf8_lossy(&direct.stdout), "hi there");
}

#[test]
fn a_failing_operator_command_propagates_its_exit_code() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop");

    let args = ["kv", "frobnicate", NAMESPACE];
    let failed = daemon.organismctl(&["celld", "shop", "--", args[0], args[1], args[2]]);
    let direct = direct_celld(&harness, &bucket, "shop", &args);

    assert!(!direct.status.success(), "{direct:?}");
    assert_eq!(failed.status.code(), direct.status.code(), "{failed:?}");
    assert_eq!(failed.stderr, direct.stderr, "{failed:?}");
}

#[test]
fn refuses_commands_outside_the_apps_fleet() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop");

    let run = |app: &str, args: Value| {
        daemon.request(
            "POST",
            &format!("/apps/{app}/celld"),
            Some(json!({ "args": args })),
        )
    };
    assert_eq!(run("missing", json!(["diagnose"])).0, 404);
    assert_eq!(run("shop", json!(["deploy", "."])).0, 400);
    assert_eq!(run("shop", json!([])).0, 400);
    let (status, body) = run(
        "shop",
        json!(["kv", "list", NAMESPACE, "--bucket", "other"]),
    );
    assert_eq!(status, 400);
    assert!(
        body["error"].as_str().unwrap().contains("--bucket"),
        "{body}"
    );

    for args in [
        json!(["r2", "put", "files", "leak", "--path", "/proc/self/environ"]),
        json!([
            "kv",
            "put",
            NAMESPACE,
            "leak",
            "--path",
            "/proc/self/environ"
        ]),
        json!(["kv", "bulk", "put", NAMESPACE, "seed.json"]),
        json!(["kv", "bulk", "get", NAMESPACE, "export.json"]),
        json!(["d1", "execute", "db", "--command", "select 1"]),
    ] {
        let (status, body) = run("shop", args.clone());
        assert_eq!(status, 400, "{args}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("aren't supported remotely"),
            "{args}: {body}"
        );
    }

    let refused = daemon.organismctl(&["celld", "missing", "--", "diagnose"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("App missing does not exist"),
        "{refused:?}"
    );
}

#[test]
fn a_quiet_operator_command_dies_with_its_client_and_sees_no_daemon_secrets() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(TOKEN.to_string()),
            ..DaemonConfig::default()
        },
    );
    serving_app(&harness, &bucket, &daemon, "shop");
    // A frozen Node leaves `kv get` waiting, without output, on its answer.
    let node = freeze_node(&daemon, "shop");

    let client = start_kv_get(&daemon, "shop");
    let command = wait_for_operator(&daemon, "kv");

    let environ = std::fs::read(format!("/proc/{command}/environ")).unwrap();
    let environ: Vec<String> = environ
        .split(|&byte| byte == 0)
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect();
    assert!(
        environ.contains(&format!("CELLD_BUCKET={}/shop", bucket.name)),
        "{environ:?}"
    );
    assert!(
        !environ
            .iter()
            .any(|entry| entry.starts_with("ORGANISM_API_TOKEN=") || entry.contains(TOKEN)),
        "{environ:?}"
    );

    drop(client);
    wait_until("the operator command to be killed", KILL_TIMEOUT, || {
        (!process_alive(command)).then_some(())
    });
    thaw(node);
}

#[test]
fn deleting_an_app_kills_its_operator_commands_first() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    serving_app(&harness, &bucket, &daemon, "shop");
    let node = freeze_node(&daemon, "shop");
    let mut client = start_kv_get(&daemon, "shop");
    let command = wait_for_operator(&daemon, "kv");

    let deleting = {
        let socket = daemon.socket.clone();
        std::thread::spawn(move || {
            let mut stream = UnixStream::connect(socket).unwrap();
            write!(
                stream,
                "DELETE /apps/shop HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        })
    };

    // The command is killed while the frozen Node still holds the delete
    // up, and its client hears SIGKILL's exit code.
    client.set_read_timeout(Some(KILL_TIMEOUT)).unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.contains(r#"{"exit":137}"#), "{response}");
    assert!(!process_alive(command));
    // No new command starts on an App being deleted.
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/celld",
        Some(json!({ "args": ["kv", "get", NAMESPACE, "greeting"] })),
    );
    assert_eq!(status, 409, "{body}");

    thaw(node);
    let response = deleting.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    assert!(bucket.keys("shop").is_empty());
}

#[test]
fn failed_delete_cancels_an_existing_operator_and_unroutes_a_served_host() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    );
    serving_app(&harness, &bucket, &daemon, "shop");
    let (status, response) =
        daemon.request("PUT", "/apps/shop/secrets", Some(json!({ "KEY": "value" })));
    assert_eq!(status, 200, "{response}");
    wait_until("the App to serve its Host", NODE_TIMEOUT, || {
        let (status, body) = daemon.ingress("shop.test", "/");
        (status == 200 && body == "hello from celld").then_some(())
    });
    let node = freeze_node(&daemon, "shop");
    let mut client = start_kv_get(&daemon, "shop");
    let command = wait_for_operator(&daemon, "kv");
    proxy.refuse_matching(Some("_organism/secrets/shop"));

    let deleting = std::thread::scope(|scope| {
        let deleting = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        // The running command is cancelled even though cleanup will fail.
        client.set_read_timeout(Some(KILL_TIMEOUT)).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.contains(r#"{"exit":137}"#), "{response}");
        assert!(!process_alive(command));
        thaw(node);
        deleting.join().unwrap()
    });
    assert_eq!(deleting.0, 500, "{}", deleting.1);
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(app["deleting"], true, "{app}");
    assert_eq!(daemon.ingress("shop.test", "/").0, 404);
    let (status, response) = daemon.request(
        "POST",
        "/apps/shop/celld",
        Some(json!({ "args": ["diagnose"] })),
    );
    assert_eq!(status, 409, "{response}");
}

#[test]
fn deleting_an_app_kills_a_command_whose_client_stopped_reading() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    create_app(&daemon, "shop");
    // Far more output than the stream's channel, the socket and the pipe
    // hold together. `celld r2` reads the bucket directly, so no Node needs
    // to serve.
    bucket.put("shop/r2/files/big", &"x".repeat(32 << 20));

    let client = start_operator(&daemon, "shop", json!(["r2", "get", "files", "big"]));
    let command = wait_for_operator(&daemon, "r2");
    // Let the output back up until the stream waits on the client.
    std::thread::sleep(Duration::from_secs(2));
    assert!(process_alive(command), "r2 get finished without a reader");

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    assert!(!process_alive(command));
    drop(client);
}

#[test]
fn losing_the_bucket_lease_kills_running_operator_commands() {
    const LEASE_TTL: Duration = Duration::from_secs(6);
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            ..DaemonConfig::default()
        },
    );
    create_app(&daemon, "shop");
    bucket.put("shop/r2/files/big", &"x".repeat(32 << 20));
    // A client that never reads keeps `r2 get`, and its credentials, alive.
    let client = start_operator(&daemon, "shop", json!(["r2", "get", "files", "big"]));
    let command = wait_for_operator(&daemon, "r2");

    // Another daemon's write replaces the lease, so the next renewal fails.
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );

    let status = daemon.wait(LEASE_TTL);
    assert!(!status.success());
    assert!(
        !process_alive(command),
        "the operator command outlived the lease"
    );
    drop(client);
}

/// Stops the App's only Node with SIGSTOP and returns its pid.
fn freeze_node(daemon: &Daemon, app: &str) -> u32 {
    let (_, body) = daemon.request("GET", &format!("/apps/{app}"), None);
    let pid = body["nodes"][0]["pid"].as_u64().unwrap() as u32;
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGSTOP);
    }
    pid
}

fn thaw(pid: u32) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGCONT);
    }
}

/// Starts `kv get` through the API and returns the open connection without
/// reading from it.
fn start_kv_get(daemon: &Daemon, app: &str) -> UnixStream {
    start_operator(daemon, app, json!(["kv", "get", NAMESPACE, "greeting"]))
}

/// Starts `celld <args>` through the API and returns the open connection
/// without reading from it.
fn start_operator(daemon: &Daemon, app: &str, args: Value) -> UnixStream {
    let body = json!({ "args": args }).to_string();
    let mut stream = UnixStream::connect(&daemon.socket).unwrap();
    write!(
        stream,
        "POST /apps/{app}/celld HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    stream
}

/// The pid of the one `celld <command>` process organismd is running.
fn wait_for_operator(daemon: &Daemon, command: &str) -> u32 {
    let parent = daemon.pid().to_string();
    let prefix = format!("celld\0{command}\0");
    wait_until(
        &format!("organismd to start celld {command}"),
        KILL_TIMEOUT,
        || {
            std::fs::read_dir("/proc").ok()?.find_map(|entry| {
                let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let ppid = stat.rsplit_once(") ")?.1.split(' ').nth(1)?;
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                (ppid == parent && cmdline.starts_with(prefix.as_bytes())).then_some(pid)
            })
        },
    )
}

fn create_app(daemon: &Daemon, name: &str) {
    let (status, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": name, "hosts": [format!("{name}.test")] })),
    );
    assert_eq!(status, 201, "create {name}: {body}\n{}", daemon.logs());
}

/// Creates the App, deploys a Worker with a KV binding into its Prefix, and
/// waits until its Node serves it.
fn serving_app(harness: &Harness, bucket: &TestBucket, daemon: &Daemon, name: &str) {
    create_app(daemon, name);
    deploy(harness, bucket, name);
    wait_until(&format!("{name}'s Node to serve"), NODE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", &format!("/apps/{name}"), None);
        app["nodes"][0]["internalPort"].as_u64()
    });
}

/// Stands in for a Commit: writes a Deployment straight into the App's
/// Prefix with celld's own deploy command.
fn deploy(harness: &Harness, bucket: &TestBucket, app: &str) {
    let project = tempfile::TempDir::new().unwrap();
    std::fs::write(
        project.path().join("wrangler.json"),
        json!({
            "name": app,
            "main": "index.js",
            "no_bundle": true,
            "compatibility_date": "2026-09-01",
            "kv_namespaces": [{ "binding": "VALUES", "id": NAMESPACE }],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        project.path().join("index.js"),
        "export default { fetch() { return new Response('hello from celld'); } };",
    )
    .unwrap();
    let mut command = harness.celld();
    command.arg("deploy").arg(project.path()).arg("--json");
    let deployed = fleet(harness, bucket, app, &mut command).output().unwrap();
    assert!(deployed.status.success(), "celld deploy: {deployed:?}");
}

/// Runs celld by hand against the App's Fleet, the way an operator would
/// without organismd.
fn direct_celld(harness: &Harness, bucket: &TestBucket, app: &str, args: &[&str]) -> Output {
    let mut command = harness.celld();
    command.args(args);
    fleet(harness, bucket, app, &mut command).output().unwrap()
}

fn fleet<'a>(
    harness: &Harness,
    bucket: &TestBucket,
    app: &str,
    command: &'a mut std::process::Command,
) -> &'a mut std::process::Command {
    command
        .env("CELLD_BUCKET", format!("{}/{app}", bucket.name))
        .env("S3_ENDPOINT", &harness.minio.endpoint)
        .env("AWS_REGION", &harness.minio.region)
        .env("CELLD_ADDR", "127.0.0.1:0")
        .env("CELLD_INTERNAL_ADDR", "127.0.0.1:0")
        .env("AWS_ACCESS_KEY_ID", &harness.minio.access_key)
        .env("AWS_SECRET_ACCESS_KEY", &harness.minio.secret_key)
}
