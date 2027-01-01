//! INFRA-446: workerd starts at the first Commit through the App API.

mod harness;

use std::io::Write as _;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use harness::{
    DaemonConfig, FakePublic, Harness, child_pids, counter, free_blocks, greeter, http_get,
    only_worker, pingap_routes, process_alive, process_no_new_privs, signal, wait_until,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[test]
fn native_private_api_binding_preserves_grants_auth_and_scope() {
    let harness = Harness::start();
    let http_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        // A later daemon's App can take an earlier one's port, where a kept
        // connection is dead.
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    for (listen, available) in [
        (Some("127.0.0.1:0"), true),
        (None, false),
        (Some("0.0.0.0:0"), false),
    ] {
        let bucket = harness.bucket();
        let daemon = harness.daemon_with(
            &bucket,
            DaemonConfig {
                // Enable TCP without any break-glass bearer.
                api_token: listen.map(|_| String::new()),
                api_listen: listen.map(|address| address.parse().unwrap()),
                sandbox_api_apps: vec!["granted".into()],
                ..DaemonConfig::default()
            },
        );
        let mint = |body: Value| daemon.mint(body).value;
        let observer = mint(json!({"name": "console", "role": "observer"}));
        let deploy = mint(json!({
            "name": "deploy", "role": "deploy", "scope": {"stack": "Other", "stages": ["prod"]}
        }));
        let artifact = daemon.stage(json!({
            "module": {"name": "worker.js", "content": r#"
                export default { async fetch(request, env) {
                    const route = new URL(request.url).pathname;
                    const auth = request.headers.get('Authorization');
                    const headers = auth === null ? {} : { Authorization: auth };
                    const api = env.__ORGANISM_CONSOLE_API;
                    if (route === '/global') {
                        try { return await fetch(env.TEST_ORIGIN + '/status', { headers }); }
                        catch { return new Response(null, { status: 502 }); }
                    }
                    if (!api) return new Response(null, { status: 501 });
                    // Even this unrelated origin is sent to the one bound daemon listener.
                    const path = route === '/scope' ? '/apps/granted/workers' :
                        route === '/admin' ? '/api-tokens' : '/status';
                    return api.fetch('http://other.invalid' + path, { headers, redirect: 'manual' });
                }};
            "#},
            "config": {"compatibility_date": "2026-11-17", "vars": {
                "TEST_ORIGIN": daemon.remote.map(|remote| format!("http://{remote}"))
            }},
        }));
        let mut origins = Vec::new();
        let apps = if available {
            &["granted", "unlisted"][..]
        } else {
            &["granted"][..]
        };
        for &app in apps {
            daemon.create_app(app);
            daemon.commit(app, &artifact);
            let port = daemon.request("GET", &format!("/apps/{app}"), None).1["port"]
                .as_u64()
                .unwrap();
            origins.push(format!("http://127.0.0.1:{port}"));
        }
        let probe = |origin: &str, path: &str, bearer: Option<&str>| {
            let request = client.get(format!("{origin}{path}"));
            let request = match bearer {
                Some(bearer) => request.bearer_auth(bearer),
                None => request,
            };
            http_runtime.block_on(async { request.send().await.unwrap().status() })
        };
        let granted = &origins[0];
        if !available {
            assert_eq!(
                probe(granted, "/status", Some(&observer)),
                501,
                "{listen:?}"
            );
            continue;
        }
        assert_eq!(probe(granted, "/status", None), 401);
        assert_eq!(probe(granted, "/status", Some("invalid")), 401);
        assert_eq!(probe(granted, "/status", Some(&observer)), 200);
        assert_eq!(probe(granted, "/admin", Some(&observer)), 403);
        assert_eq!(probe(granted, "/scope", Some(&observer)), 200);
        assert_eq!(probe(granted, "/scope", Some(&deploy)), 403);
        assert_eq!(probe(&origins[1], "/status", Some(&observer)), 501);
        // App Workers' global fetch may reach loopback (the explicit network
        // service), so only Landlock keeps an App off the API: the granted App
        // reaches it, an ungranted one is refused when the sandbox is on.
        assert_eq!(probe(&origins[0], "/global", Some(&observer)), 200);
        let ungranted = if harness::sandbox_mode() == "landlock" {
            502
        } else {
            200
        };
        assert_eq!(probe(&origins[1], "/global", Some(&observer)), ungranted);
    }
}

/// Link-local and cloud metadata addresses (AWS, Google, Azure, Alibaba,
/// Oracle, Scaleway, IPv4-mapped forms) are denied to an App Worker whatever
/// the sandbox mode, while loopback stays reachable.
#[test]
fn app_workers_cannot_reach_link_local_addresses() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, DaemonConfig::default());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let outside = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0; 1024];
            let _ = std::io::Read::read(&mut stream, &mut request);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    let artifact = daemon.stage(json!({
        "module": {"name": "worker.js", "content": r#"
            export default { async fetch(request) {
                const url = new URL(request.url).searchParams.get('url');
                try {
                    const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
                    return new Response('reached ' + response.status);
                } catch (error) { return new Response('failed ' + error); }
            }};
        "#},
        "config": {"compatibility_date": "2026-11-17"},
    }));
    daemon.create_app("linklocal");
    daemon.commit("linklocal", &artifact);
    let probe = |target: &str| {
        let (status, body) = daemon.app_get("linklocal", &format!("/?url={target}"));
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        body
    };
    assert_eq!(
        probe(&format!("http://127.0.0.1:{outside}/")),
        "reached 200"
    );
    for target in [
        "http://169.254.169.254/",
        "http://169.254.1.1:80/",
        "http://[fe80::1]:80/",
        "http://[fd00:ec2::254]:80/",
        "http://100.100.100.200/",
        "http://[fd20:ce::254]:80/",
        "http://168.63.129.16/",
        "http://[fd00:c1::a9fe:a9fe]:80/",
        "http://[fd00:42::42]:80/",
        "http://[::ffff:169.254.169.254]/",
        "http://[::ffff:168.63.129.16]/",
    ] {
        let body = probe(target);
        assert!(body.starts_with("failed"), "{target}: {body}");
        // workerd names its filter's refusal. Without the deny,
        // 169.254.169.254 hangs until the 5 s abort, so a refusal is told
        // apart from a timeout and from a host that is merely unreachable.
        assert!(
            body.contains("Network connection failed: connecting to ")
                && body.contains(" is not allowed"),
            "{target}: {body}"
        );
        assert!(
            !body.contains("imeout") && !body.contains("bort"),
            "{target}: {body}"
        );
    }
}

#[test]
fn native_secrets_are_sealed_and_restored_from_the_accepted_commit() {
    use age::secrecy::ExposeSecret as _;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let plaintext = "synthetic-never-store-in-plaintext";
    let route = "/apps/native/commit";
    let prefix = "_organism/secrets/native";
    let worker = json!({
        "module": { "name": "worker.js", "content": r#"
            export default { async fetch(request, env) {
                const bytes = new Uint8Array(await crypto.subtle.sign('HMAC', env.KEY, new Uint8Array([1])));
                const signature = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
                const jwk = new Uint8Array(await crypto.subtle.sign('HMAC', env.JWK, new Uint8Array([1])));
                const same = jwk.every((byte, i) => byte === bytes[i]) && jwk.length === bytes.length;
                return Response.json([env.TEXT, env.JSON, env.KEY.type, env.KEY.extractable, signature, same]);
            }};
        "# },
        "config": { "compatibility_date": "2026-09-01" },
    });
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("native");
    let artifact = daemon.stage(worker);
    let request = json!({
        "defaultScript": "native", "workers": [{ "script": "native", "artifact": artifact }],
        "secrets": { "native": {
            "TEXT": { "type": "secret_text", "text": plaintext },
            "JSON": { "type": "json", "json": { "enabled": true } },
            "KEY": { "type": "secret_key", "keyBase64": "c3ludGhldGljLWhtYWM=",
                "algorithm": { "name": "HMAC", "hash": "SHA-256" }, "usages": ["sign"] },
            "JWK": { "type": "secret_key", "keyJwk": { "kty": "oct", "k": "c3ludGhldGljLWhtYWM", "alg": "HS256" },
                "algorithm": { "name": "HMAC", "hash": "SHA-256" }, "usages": ["sign"] }
        } }
    });
    let (status, response) = daemon.request("POST", route, Some(request.clone()));
    assert_eq!(status, 409, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("secrets identity")
    );
    assert!(bucket.keys(prefix).is_empty());
    assert!(!daemon.logs().contains(plaintext));
    assert!(daemon.stop().success());

    let identity = age::x25519::Identity::generate();
    let boot = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                secrets_identity: Some(identity.to_string().expose_secret().to_owned()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = boot();
    for (method, path) in [
        ("PUT", "/apps/native/secrets"),
        ("POST", "/apps/native/tokens"),
        ("DELETE", "/apps/native/tokens/test"),
        ("POST", "/apps/native/tokens/cleanup"),
    ] {
        assert_eq!(
            daemon.request(method, path, None).0,
            404,
            "retired route {path}"
        );
    }
    assert!(!daemon.logs().contains("secret broker listening"));
    let mut malformed = request.clone();
    malformed["secrets"]["native"]["KEY"]["extractable"] = json!(plaintext);
    let (status, failure) = daemon.request("POST", route, Some(malformed));
    assert_eq!(status, 400);
    assert!(!failure.to_string().contains(plaintext));
    assert!(bucket.keys(prefix).is_empty());

    let mut bad = request.clone();
    bad["secrets"]["native"]["KEY"]["keyBase64"] = json!(plaintext);
    let (status, failure) = daemon.request("POST", route, Some(bad));
    assert_eq!(status, 400);
    assert!(!failure.to_string().contains(plaintext));
    assert!(
        bucket.keys(prefix).is_empty(),
        "failed candidate left a set"
    );
    assert_eq!(
        daemon.request("GET", "/apps/native", None).1["version"],
        Value::Null
    );

    let (status, result) = daemon.request("POST", route, Some(request));
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let record = bucket.get("_organism/apps/native.json").unwrap();
    assert!(!record.contains(plaintext));
    let record: Value = serde_json::from_str(&record).unwrap();
    let key = format!(
        "{prefix}/{}/sets/{}.age",
        record["created"],
        record["secretSet"].as_str().unwrap()
    );
    assert_eq!(bucket.keys(prefix), std::slice::from_ref(&key));
    let ciphertext = bucket.get(&key).unwrap();
    assert!(ciphertext.starts_with("age-encryption.org/v1\n"));
    assert!(!ciphertext.contains(plaintext));
    assert!(!daemon.logs().contains(plaintext));
    let assert_serves = |daemon: &harness::Daemon| {
        let (_, app) = daemon.request("GET", "/apps/native", None);
        assert_eq!(app["version"], result["version"], "{app}");
        assert_eq!(
            http_get(&format!("127.0.0.1:{}", app["port"]), "/"),
            (
                200,
                json!([plaintext, {"enabled":true}, "secret", false,
                "06c6a3b518ee9c99aff645b1350a489f61c984cd16812154b05fa376dff90b25", true])
                .to_string()
            )
        );
    };
    assert_serves(&daemon);
    assert!(daemon.stop().success());
    let daemon = boot();
    assert_serves(&daemon);
    assert_eq!(daemon.request("DELETE", "/apps/native", None).0, 204);
    assert!(bucket.keys(prefix).is_empty());
    assert!(!daemon.logs().contains(plaintext));
}

#[test]
fn idle_app_reclaims_a_secret_set_with_a_lost_put_acknowledgement() {
    use age::secrecy::ExposeSecret as _;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let prefix = "_organism/secrets/idle";
    let identity = age::x25519::Identity::generate();
    let boot = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                secrets_identity: Some(identity.to_string().expose_secret().to_string()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = boot();
    daemon.create_app("idle");
    let artifact = daemon.stage(greeter("hello"));
    let mut commit = only_worker("idle", &artifact);
    commit["secrets"] =
        json!({"idle":{"TOKEN":{"type":"secret_text","text":"synthetic orphans are cleaned"}}});
    proxy.hold_first_response_matching(&format!("PUT /{}/{prefix}", bucket.name));
    thread::scope(|scope| {
        let committing = scope.spawn(|| daemon.request("POST", "/apps/idle/commit", Some(commit)));
        wait_until(
            "the acknowledged-by-storage secret set PUT",
            Duration::from_secs(10),
            || proxy.holding_response().then_some(()),
        );
        assert_eq!(bucket.keys(prefix).len(), 1);
        proxy.refuse_matching(Some(&format!("DELETE /{}/{prefix}", bucket.name)));
        proxy.drop_held_response();
        assert_eq!(committing.join().unwrap().0, 500);
    });
    assert!(daemon.stop().success());
    assert_eq!(bucket.keys(prefix).len(), 1, "cleanup was refused");
    proxy.refuse_matching(None);
    let daemon = boot();
    wait_until(
        "the idle App's abandoned secret set to be reclaimed",
        Duration::from_secs(10),
        || bucket.keys(prefix).is_empty().then_some(()),
    );
    assert_eq!(
        daemon.request("GET", "/apps/idle", None).1["version"],
        Value::Null
    );
}

#[test]
fn late_secret_put_after_a_bucket_lease_handoff_and_delete_is_reclaimed() {
    use age::secrecy::ExposeSecret as _;
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let writer = harness.proxy();
    let reader = harness.proxy();
    let identity = age::x25519::Identity::generate();
    let boot = |endpoint: &str| {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(endpoint.to_string()),
                secrets_identity: Some(identity.to_string().expose_secret().to_string()),
                lease_ttl_seconds: Some(3),
                ..DaemonConfig::default()
            },
        )
    };
    let name = "late-set";
    let prefix = "_organism/secrets/late-set";
    let mut daemon = boot(&writer.endpoint);
    daemon.create_app(name);
    let artifact = daemon.stage(greeter("hello"));
    let mut commit = only_worker(name, &artifact);
    commit["secrets"] =
        json!({name:{"TOKEN":{"type":"secret_text","text":"synthetic late secret"}}});
    let body = commit.to_string();
    writer.hold_first_matching(&format!("PUT /{}/{prefix}", bucket.name));
    let mut socket = UnixStream::connect(&daemon.socket).unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(socket, "POST /apps/{name}/commit HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    wait_until(
        "the staged PUT held before storage",
        Duration::from_secs(8),
        || writer.holding().then_some(()),
    );
    assert!(bucket.keys(prefix).is_empty());
    assert!(!daemon.kill().success());

    // Wait for the killed daemon's shortest supported Bucket lease and margin.
    thread::sleep(Duration::from_secs(7));
    reader.hold_first_response_matching("list-type=2&prefix=_organism%2Fsecrets%2F");
    let daemon = boot(&reader.endpoint);
    wait_until(
        "the successor's first empty secret-set scan",
        Duration::from_secs(8),
        || reader.holding_response().then_some(()),
    );
    reader.forward_held_response();
    assert_eq!(
        daemon.request("DELETE", &format!("/apps/{name}"), None).0,
        204
    );
    daemon.create_app(name);
    writer.forward_held();
    wait_until(
        "the abandoned PUT to reach storage",
        Duration::from_secs(8),
        || (!bucket.keys(prefix).is_empty()).then_some(()),
    );
    wait_until(
        "the retired incarnation's secret set to be reclaimed",
        Duration::from_secs(12),
        || bucket.keys(prefix).is_empty().then_some(()),
    );
    assert_eq!(
        daemon.request("GET", &format!("/apps/{name}"), None).1["version"],
        Value::Null
    );
}

#[test]
fn public_router_preserves_worker_owned_websocket_upgrade() {
    use std::net::TcpStream;
    use tungstenite::{Message, client, client::IntoClientRequest as _};

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let socket = daemon.stage(json!({
        "module": {"name": "socket.js", "content": r#"
            export default {
              fetch(request) {
                if (request.headers.get('upgrade') !== 'websocket') return new Response('socket');
                const [client, server] = Object.values(new WebSocketPair());
                server.accept();
                server.addEventListener('message', event => server.send('worker: ' + event.data));
                return new Response(null, { status: 101, webSocket: client });
              },
            };
        "#},
        "config": {"compatibility_date": "2026-09-01"},
    }));
    let shop = daemon.stage(greeter("default"));
    let (status, result) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [
                {"artifact": socket, "script": "socket", "service": {}},
                {"artifact": shop, "script": "shop"},
            ],
        })),
    );
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let (status, workers) = daemon.request("GET", "/apps/shop/workers", None);
    assert_eq!(status, 200, "{workers}");
    assert_eq!(workers["workers"].as_array().unwrap().len(), 2, "{workers}");
    for name in ["__organism-router", "organism-router"] {
        let (status, body) = daemon.request("GET", &format!("/apps/shop/logs?worker={name}"), None);
        assert_eq!(status, 404, "{body}");
    }
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let port = view["port"].as_u64().unwrap() as u16;
    let timeout = Duration::from_secs(5);
    let stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    let mut upgrade = format!("ws://socket.example:{port}/")
        .into_client_request()
        .unwrap();
    // A client that takes compression gets the Worker's upgrade untouched.
    upgrade
        .headers_mut()
        .insert("Accept-Encoding", "br, gzip".parse().unwrap());
    let (mut ws, response) = client(upgrade, stream).unwrap();
    assert_eq!(response.status().as_u16(), 101);
    assert!(!response.headers().contains_key("content-encoding"));
    ws.send(Message::Text("hello".into())).unwrap();
    assert_eq!(ws.read().unwrap().into_text().unwrap(), "worker: hello");
}

fn raw_router_request(address: &str, request: &str) -> (u16, String) {
    use std::io::Read as _;
    use std::net::TcpStream;

    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&address.parse().unwrap(), timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        body.into(),
    )
}

/// A reply as it crossed the wire: header names lowercased and repeats kept,
/// the body dechunked but still encoded. `complete` is false when the
/// connection ended before the framing did.
struct Wire {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    complete: bool,
}

impl Wire {
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.all(name).first().copied()
    }

    fn vary(&self) -> Vec<String> {
        self.all("vary")
            .iter()
            .flat_map(|value| value.split(','))
            .map(|token| token.trim().to_ascii_lowercase())
            .collect()
    }

    /// The decoded body, or as much of it as the bytes so far give.
    fn decoded(&self) -> (Vec<u8>, bool) {
        use std::io::Read as _;

        let mut decoded = Vec::new();
        let body = self.body.as_slice();
        let whole = match self.header("content-encoding") {
            Some("gzip") => flate2::read::GzDecoder::new(body)
                .read_to_end(&mut decoded)
                .is_ok(),
            Some("br") => brotli_decompressor::Decompressor::new(body, 4096)
                .read_to_end(&mut decoded)
                .is_ok(),
            _ => {
                decoded.extend_from_slice(body);
                true
            }
        };
        (decoded, whole)
    }
}

/// Parses what has arrived of a reply; None until its head is complete.
fn wire(bytes: &[u8]) -> Option<Wire> {
    let end = bytes.windows(4).position(|four| four == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&bytes[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().unwrap();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    let mut wire = Wire {
        status,
        headers,
        body: Vec::new(),
        complete: false,
    };
    let mut rest = &bytes[end + 4..];
    if wire.header("transfer-encoding") != Some("chunked") {
        wire.complete = wire
            .header("content-length")
            .is_some_and(|length| length.parse() == Ok(rest.len()));
        wire.body = rest.to_vec();
        return Some(wire);
    }
    while let Some(line) = rest.windows(2).position(|two| two == b"\r\n") {
        let size = std::str::from_utf8(&rest[..line]).unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        rest = &rest[line + 2..];
        if size == 0 {
            wire.complete = true;
            break;
        }
        wire.body.extend_from_slice(&rest[..size.min(rest.len())]);
        rest = rest.get(size + 2..).unwrap_or_default();
    }
    Some(wire)
}

fn send_wire(
    address: &str,
    method: &str,
    host: &str,
    path: &str,
    headers: &str,
) -> std::net::TcpStream {
    let timeout = Some(Duration::from_secs(10));
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream.set_read_timeout(timeout).unwrap();
    stream.set_write_timeout(timeout).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n"
    )
    .unwrap();
    stream
}

/// Reads until `enough` of the reply has arrived or the connection ends.
fn read_wire(
    stream: &mut std::net::TcpStream,
    received: &mut Vec<u8>,
    enough: impl Fn(&Wire) -> bool,
) -> Wire {
    use std::io::Read as _;

    let mut buffer = [0; 4096];
    loop {
        if let Some(wire) = wire(received)
            && enough(&wire)
        {
            return wire;
        }
        match stream.read(&mut buffer) {
            // A reset ends a connection as surely as a close does.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
            Err(error) => panic!("{error}: {}", String::from_utf8_lossy(received)),
            Ok(0) => break,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
        }
    }
    wire(received).expect("a reply head")
}

fn fetch_wire(address: &str, method: &str, host: &str, path: &str, headers: &str) -> Wire {
    let mut stream = send_wire(address, method, host, path, headers);
    read_wire(&mut stream, &mut Vec::new(), |_| false)
}

/// A client that takes either coding the router offers.
const ACCEPT: &str = "Accept-Encoding: br, gzip\r\n";

/// Replies as the query asks: `type`, `size`, `status`, `empty`, `manual`, and
/// any `h-<name>` header. The paths below it stream.
const REPLIER: &str = r#"
    let released = false, cancelled = 0;
    const text = size => 'organism '.repeat(Math.ceil(size / 9)).slice(0, size);
    const bytes = value => new TextEncoder().encode(value);
    const stream = (source) => new Response(new ReadableStream(source), {
      headers: { 'Content-Type': 'text/plain' },
    });
    export default {
      fetch(request) {
        const { pathname, searchParams: query } = new URL(request.url);
        switch (pathname) {
          case '/throw': throw new Error('boom');
          case '/release': released = true; return new Response('released');
          case '/cancelled': return new Response(String(cancelled));
          case '/gated':
          case '/broken':
            released = false;
            return stream({
              async start(controller) {
                controller.enqueue(bytes('first ' + text(4096)));
                while (!released) await scheduler.wait(20);
                if (pathname === '/broken') return controller.error(new Error('boom'));
                controller.enqueue(bytes(' last'));
                controller.close();
              },
            });
          case '/endless':
            return stream({
              async pull(controller) {
                await scheduler.wait(20);
                controller.enqueue(crypto.getRandomValues(new Uint8Array(16384)));
              },
              cancel() { cancelled++; },
            });
          case '/short': return stream({ start(c) { c.enqueue(bytes('short')); c.close(); } });
        }
        const headers = new Headers({ 'Content-Type': query.get('type') ?? 'text/plain' });
        if (query.get('type') === '') headers.delete('Content-Type');
        for (const [name, value] of query) {
          if (name.startsWith('h-')) headers.append(name.slice(2), value);
        }
        const status = Number(query.get('status') ?? 200);
        const body = query.has('empty') || [204, 304].includes(status)
          ? null
          : bytes(text(Number(query.get('size') ?? 4096)));
        const init = { status, headers };
        if (query.has('manual')) init.encodeBody = 'manual';
        return new Response(body, init);
      }
    };
"#;

fn replier_text(size: usize) -> Vec<u8> {
    "organism ".bytes().cycle().take(size).collect()
}

/// Commits `REPLIER` as the primary Worker of `shop`, beside a Worker of
/// static assets reached as `files`.
fn commit_replier(daemon: &harness::Daemon) -> String {
    daemon.create_app("shop");
    let replier = daemon.stage(json!({
        "module": {"name": "replier.js", "content": REPLIER},
        "config": {"compatibility_date": "2026-09-01"},
    }));
    let files = daemon.stage(json!({
        "assets": [stage_asset(daemon, "page.html", &replier_text(4096))],
        "config": {"compatibility_date": "2026-09-01", "assets": {}},
    }));
    let (status, result) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [
                {"artifact": replier, "script": "shop"},
                {"artifact": files, "script": "files", "service": {}},
            ],
        })),
    );
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    daemon.app_address("shop")
}

/// Asserts that `reply` is `expected`, encoded as `encoding`, and that encoding it
/// made the body on the wire smaller.
fn assert_encoded(reply: &Wire, encoding: Option<&str>, expected: &[u8], case: &str) {
    assert_eq!(reply.header("content-encoding"), encoding, "{case}");
    assert!(reply.complete, "{case}");
    assert_eq!(reply.decoded(), (expected.to_vec(), true), "{case}");
    if encoding.is_some() {
        assert!(reply.body.len() < expected.len(), "{case}");
        assert_eq!(reply.header("content-length"), None, "{case}");
    }
}

#[test]
fn public_router_compresses_by_the_clients_accept_encoding_and_the_reply_type() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = commit_replier(&daemon);
    let get =
        |path: &str, headers: &str| fetch_wire(&address, "GET", "shop.example", path, headers);
    let full = replier_text(4096);

    for (accept, encoding) in [
        ("gzip", Some("gzip")),
        ("br", Some("br")),
        ("gzip, br", Some("br")),
        ("gzip, deflate, br, zstd", Some("br")),
        ("GZip", Some("gzip")),
        ("br;q=0.5, gzip;q=0.8", Some("gzip")),
        ("br ; Q=0, gzip", Some("gzip")),
        ("br;q=0, gzip;q=0.000", None),
        ("*", Some("br")),
        ("*;q=0", None),
        ("*, br;q=0", Some("gzip")),
        ("gzip;q=0.5, *;q=0.9", Some("br")),
        ("identity, br;q=0.5", None),
        ("identity;q=0.5, gzip", Some("gzip")),
        ("identity, gzip", Some("gzip")),
        ("identity;q=0, deflate", None),
        ("zstd, deflate", None),
        ("", None),
        (";;;,,, ;q=1", None),
        ("gzip;q=banana", None),
        ("gzip;q=2", None),
        ("br;q=, gzip", Some("gzip")),
        ("br;q=banana, *", Some("gzip")),
    ] {
        let reply = get("/", &format!("Accept-Encoding: {accept}\r\n"));
        assert_eq!(reply.status, 200, "{accept}");
        assert_encoded(&reply, encoding, &full, accept);
        assert_eq!(reply.vary(), ["accept-encoding"], "{accept}");
    }
    let plain = get("/", "");
    assert_encoded(&plain, None, &full, "no Accept-Encoding");
    assert_eq!(plain.vary(), ["accept-encoding"]);
    assert_eq!(plain.header("content-length"), Some("4096"));

    for (kind, eligible) in [
        ("text/html; charset=utf-8", true),
        ("TEXT/CSS", true),
        ("application/json", true),
        ("Application/JSON ;charset=UTF-8", true),
        ("application/javascript", true),
        ("application/xml", true),
        ("image/svg%2Bxml", true),
        ("application/manifest%2Bjson", true),
        ("application/wasm", true),
        ("application/ld%2Bjson", true),
        ("application/atom%2Bxml", true),
        ("text/event-stream", false),
        ("Text/Event-Stream; charset=utf-8", false),
        ("image/png", false),
        ("application/octet-stream", false),
        ("font/woff2", false),
        ("", false),
    ] {
        let reply = get(&format!("/?type={}", kind.replace(' ', "%20")), ACCEPT);
        assert_encoded(&reply, eligible.then_some("br"), &full, kind);
        assert_eq!(!reply.vary().is_empty(), eligible, "{kind}");
    }

    // Only a declared length reaches the router from a Worker.
    for (size, encoding) in [(1023, None), (1024, Some("br"))] {
        let reply = get(&format!("/?size={size}&h-content-length={size}"), ACCEPT);
        assert_encoded(&reply, encoding, &replier_text(size), "size floor");
        // Under the floor every client gets the same bytes, so nothing varies.
        assert_eq!(!reply.vary().is_empty(), encoding.is_some(), "{size}");
    }
    let short = get("/short", ACCEPT);
    assert_eq!(short.header("content-encoding"), Some("br"));
    assert_eq!(short.decoded(), (b"short".to_vec(), true));
    let undeclared = get("/?size=100", ACCEPT);
    assert_encoded(&undeclared, Some("br"), &replier_text(100), "undeclared");

    // More than the router reads at once.
    for encoding in ["gzip", "br"] {
        let headers = format!("Accept-Encoding: {encoding}\r\n");
        let reply = get("/?size=300000", &headers);
        assert_encoded(&reply, Some(encoding), &replier_text(300_000), "large");
    }
}

#[test]
fn public_router_compression_rebuilds_only_what_it_may() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = commit_replier(&daemon);
    let get = |path: &str| fetch_wire(&address, "GET", "shop.example", path, ACCEPT);
    let full = replier_text(4096);

    // Returned as the Worker made them: no encoding of the router's, no Vary.
    let none: &[u8] = b"";
    for (query, status, encoding, body) in [
        ("status=204", 204, None, none),
        ("status=206", 206, None, &full),
        ("status=304", 304, None, none),
        ("h-cache-control=public,%20No-Transform", 200, None, &full),
        ("h-content-encoding=gzip&manual", 200, Some("gzip"), &full),
        (
            "h-content-encoding=identity&manual",
            200,
            Some("identity"),
            &full,
        ),
    ] {
        let reply = get(&format!("/?{query}&h-etag=%22tag%22"));
        assert_eq!(reply.status, status, "{query}");
        assert_eq!(reply.header("content-encoding"), encoding, "{query}");
        assert_eq!(reply.header("etag"), Some("\"tag\""), "{query}");
        assert!(reply.vary().is_empty(), "{query}: {:?}", reply.vary());
        assert_eq!(reply.body, body, "{query}");
    }
    // workerd gives the router a body and no length for a Worker's null body at
    // these statuses, so it is encoded like any reply without a length.
    for status in [200, 302] {
        let reply = get(&format!(
            "/?empty&status={status}&type=text/html&h-location=/next"
        ));
        assert_eq!(reply.status, status);
        assert_eq!(reply.header("content-encoding"), Some("br"), "{status}");
        assert!(reply.complete, "{status}");
        assert_eq!(reply.decoded(), (Vec::new(), true), "{status}");
        assert_eq!(reply.header("location"), Some("/next"), "{status}");
    }
    let head = fetch_wire(&address, "HEAD", "shop.example", "/", ACCEPT);
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-encoding"), None);
    assert!(head.vary().is_empty() && head.body.is_empty());

    for (vary, expected) in [
        ("h-vary=Origin", &["origin", "accept-encoding"][..]),
        (
            "h-vary=Origin,%20accept-ENCODING",
            &["origin", "accept-encoding"],
        ),
        ("h-vary=*", &["*"]),
    ] {
        assert_eq!(get(&format!("/?{vary}")).vary(), expected, "{vary}");
    }

    let tag = |accept: &str, tag: &str| {
        let path = format!("/?h-etag={tag}");
        let reply = fetch_wire(&address, "GET", "shop.example", &path, accept);
        reply.header("etag").unwrap().to_owned()
    };
    assert_eq!(tag(ACCEPT, "%22tag%22"), "W/\"tag\"");
    assert_eq!(tag(ACCEPT, "W/%22tag%22"), "W/\"tag\"");
    assert_eq!(tag("", "%22tag%22"), "\"tag\"");

    let redirect =
        get("/?status=302&h-location=/next&h-set-cookie=a%3D1&h-set-cookie=b%3D2&h-x-kept=yes");
    assert_eq!(redirect.status, 302);
    assert_encoded(&redirect, Some("br"), &full, "redirect");
    assert_eq!(redirect.header("location"), Some("/next"));
    assert_eq!(redirect.all("set-cookie"), ["a=1", "b=2"]);
    assert_eq!(redirect.header("x-kept"), Some("yes"));
    let missing = get("/?status=404");
    assert_eq!(missing.status, 404);
    assert_encoded(&missing, Some("br"), &full, "404");

    let plain = fetch_wire(&address, "GET", "shop.example", "/throw", "");
    let failed = get("/throw");
    assert_eq!((failed.status, failed.body), (plain.status, plain.body));
    assert_eq!(failed.status, 500);

    // A static asset's tag is weakened with it, and still revalidates.
    let asset = |headers: &str| fetch_wire(&address, "GET", "files.example", "/page", headers);
    let page = asset(ACCEPT);
    assert_eq!(page.status, 200);
    assert_encoded(&page, Some("br"), &full, "asset");
    let etag = page.header("etag").unwrap();
    assert!(etag.starts_with("W/\""), "{etag}");
    let unchanged = asset(&format!("{ACCEPT}If-None-Match: {etag}\r\n"));
    assert_eq!(unchanged.status, 304, "{etag}");
    assert!(unchanged.body.is_empty());
    let range = asset(&format!("{ACCEPT}Range: bytes=0-99\r\n"));
    // The assets service ignores Range today: the whole asset, encoded as usual.
    // A 206 would have to be sent plain.
    assert_eq!(range.status, 200);
    assert_encoded(&range, Some("br"), &full, "range");
}

#[test]
fn public_router_streams_compressed_replies_and_keeps_their_failures() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = commit_replier(&daemon);
    let release = || assert_eq!(http_get(&address, "/release"), (200, "released".into()));
    let first = [b"first ".as_slice(), &replier_text(4096)].concat();

    for (accept, encoding) in [
        ("gzip", Some("gzip")),
        ("br", Some("br")),
        ("identity", None),
    ] {
        let headers = format!("Accept-Encoding: {accept}\r\n");
        for path in ["/gated", "/broken"] {
            let mut stream = send_wire(&address, "GET", "shop.example", path, &headers);
            let mut received = Vec::new();
            // The first chunk reaches the client before the Worker writes on.
            let reply = read_wire(&mut stream, &mut received, |reply| {
                reply.decoded().0.len() >= first.len()
            });
            assert_eq!(
                reply.header("content-encoding"),
                encoding,
                "{path} {accept}"
            );
            assert_eq!(reply.decoded().0, first, "{path} {accept}");
            assert!(!reply.complete, "{path} {accept}");
            release();
            let reply = read_wire(&mut stream, &mut received, |_| false);
            if path == "/gated" {
                assert!(reply.complete, "{accept}");
                let whole = [&first[..], b" last"].concat();
                assert_eq!(reply.decoded(), (whole, true), "{accept}");
            } else {
                // Neither the HTTP framing nor the encoding ends.
                assert!(!reply.complete, "{accept}");
                assert_eq!(reply.decoded().1, encoding.is_none(), "{accept}");
            }
        }
    }

    // A client that goes away still cancels the Worker's stream.
    for (cancels, accept) in ["identity", "gzip", "br"].into_iter().enumerate() {
        let headers = format!("Accept-Encoding: {accept}\r\n");
        let mut stream = send_wire(&address, "GET", "shop.example", "/endless", &headers);
        read_wire(&mut stream, &mut Vec::new(), |reply| {
            reply.body.len() > 16384
        });
        drop(stream);
        let expected = (cancels + 1).to_string();
        wait_until(
            &format!("the Worker's {accept} stream to be cancelled"),
            Duration::from_secs(10),
            || (http_get(&address, "/cancelled").1 == expected).then_some(()),
        );
    }
}

/// Ported from the celld-era reproductions of the router's `redirect: "manual"`
/// fix (d3310ff): the router must hand a Worker's 3xx, `Location` and
/// `Set-Cookie` to the client unchanged instead of following it, with or
/// without a spoofed Access header on the request.
#[test]
fn public_router_passes_a_worker_redirect_through_unchanged() {
    use std::io::Read as _;
    use std::net::TcpStream;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let redirect = daemon.stage(json!({
        "module": {"name": "redirect.js", "content": r#"
            export default {
              fetch(request) {
                if (new URL(request.url).pathname !== '/sign-in') return new Response('followed');
                const headers = new Headers({
                  Location: 'http://127.0.0.1:1/followed',
                  'Set-Cookie': 'state=opaque; Path=/; Secure; HttpOnly',
                  'X-Seen-Jwt': String(request.headers.has('Cf-Access-Jwt-Assertion')),
                });
                return new Response(null, { status: 302, headers });
              },
            };
        "#},
        "config": {"compatibility_date": "2026-09-01"},
    }));
    let (status, result) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [{"artifact": redirect, "script": "shop"}],
        })),
    );
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", view["port"]);
    let timeout = Duration::from_secs(5);
    for spoofed in [false, true] {
        let mut stream = TcpStream::connect_timeout(&address.parse().unwrap(), timeout).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let extra = if spoofed {
            "Cf-Access-Jwt-Assertion: untrusted\r\n"
        } else {
            ""
        };
        write!(
            stream,
            "GET /sign-in HTTP/1.1\r\nHost: shop.example\r\n{extra}Connection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let head = response.to_ascii_lowercase();
        assert!(
            head.starts_with("http/1.1 302"),
            "spoofed={spoofed}: {response}"
        );
        assert!(
            head.contains("location: http://127.0.0.1:1/followed"),
            "{response}"
        );
        assert!(
            head.contains("set-cookie: state=opaque; path=/; secure; httponly"),
            "{response}"
        );
        assert!(
            head.contains("x-seen-jwt: false"),
            "spoofed={spoofed}: {response}"
        );
    }
}

/// Ported from tests/websocket_close.rs (celld #122): celld refused close
/// code 1001 on an accepted WebSocket. workerd must accept it.
#[test]
fn workerd_accepts_going_away_on_an_accepted_websocket() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("socket");
    daemon.commit_artifact(
        "socket",
        json!({
            "module": {"name": "worker.js", "content": r#"
                export default {
                  fetch(request) {
                    const [, server] = Object.values(new WebSocketPair());
                    server.accept();
                    const code = new URL(request.url).pathname === "/normal" ? 1000 : 1001;
                    try {
                      server.close(code, "going away");
                      return new Response("closed");
                    } catch (error) {
                      return new Response(error.name);
                    }
                  },
                };
            "#},
            "config": {"compatibility_date": "2026-09-01"},
        }),
    );
    assert_eq!(
        daemon.app_get("socket", "/normal"),
        (200, "closed".to_owned())
    );
    assert_eq!(
        daemon.app_get("socket", "/going-away"),
        (200, "closed".to_owned())
    );
}

/// Ported from tests/module_scope_timers.rs (celld 0.6.3 silently never ran a
/// module-scope timer outside a request). workerd refuses the operation loudly
/// at startup instead of losing it, so a Commit fails naming the global scope,
/// and the same timer set inside a handler fires.
#[test]
fn workerd_refuses_a_module_scope_timeout_loudly_and_serves_a_handler_timeout() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("timer");
    let module_scope = daemon.stage(json!({
        "module": {"name": "worker.js", "content": r#"
            setTimeout(() => {}, 0);
            export default { fetch() { return new Response("up"); } };
        "#},
        "config": {"compatibility_date": "2026-09-01"},
    }));
    let (status, result) = daemon.request(
        "POST",
        "/apps/timer/commit",
        Some(json!({"defaultScript": "timer", "workers": [{"artifact": module_scope, "script": "timer"}]})),
    );
    assert_eq!(status, 500, "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("within global scope"),
        "{result}"
    );
    daemon.commit_artifact(
        "timer",
        json!({
            "module": {"name": "worker.js", "content": r#"
                export default {
                  async fetch() {
                    let fired = false;
                    setTimeout(() => { fired = true; }, 0);
                    await new Promise(resolve => setTimeout(resolve, 10));
                    return new Response(fired ? "fired" : "pending");
                  },
                };
            "#},
            "config": {"compatibility_date": "2026-09-01"},
        }),
    );
    assert_eq!(daemon.app_get("timer", "/"), (200, "fired".to_owned()));
}

#[test]
fn public_router_caps_announced_and_chunked_bodies() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            router_body_limit: Some(5),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact(
        "shop",
        json!({
            "module": {"name": "worker.js", "content": r#"
            let hits = 0, read = 0;
            export default {
              async fetch(request) {
                switch (new URL(request.url).pathname) {
                  case '/hits': return new Response(hits + ' ' + read);
                  case '/ignore': hits++; return new Response('ignored');
                  case '/count': {
                    hits++;
                    const { length } = await request.text();
                    read++;
                    return new Response(String(length));
                  }
                  default: return new Response(await request.text());
                }
              }
            };
        "#},
            "config": {"compatibility_date": "2026-09-01"},
        }),
    );
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", view["port"]);
    let post = |path, framing, body| {
        raw_router_request(
            &address,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: shop.example\r\nConnection: close\r\n{framing}\r\n\r\n{body}"
            ),
        )
    };
    let post_method = |method, path, chunks| {
        raw_router_request(
            &address,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: shop.example\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{chunks}"
            ),
        )
        .0
    };
    assert_eq!(
        post("/echo", "Content-Length: 5", "12345"),
        (200, "12345".into())
    );
    assert_eq!(
        post(
            "/echo",
            "Transfer-Encoding: chunked",
            "2\r\n12\r\n3\r\n345\r\n0\r\n\r\n"
        ),
        (200, "12345".into())
    );
    assert_eq!(post("/ignore", "Content-Length: 6", "123456").0, 413);
    // A declared length is refused before the Worker starts.
    assert_eq!(http_get(&address, "/hits"), (200, "0 0".into()));
    // Without one the Worker is already reading, but never sees a whole body.
    assert_eq!(
        post(
            "/count",
            "Transfer-Encoding: chunked",
            "3\r\n123\r\n3\r\n456\r\n0\r\n\r\n"
        )
        .0,
        413
    );
    assert_eq!(http_get(&address, "/hits"), (200, "1 0".into()));
    // GET and HEAD bodies cannot be streamed, so they are still counted first.
    assert_eq!(
        post_method("GET", "/ignore", "3\r\n123\r\n3\r\n456\r\n0\r\n\r\n"),
        413
    );
    assert_eq!(http_get(&address, "/hits"), (200, "1 0".into()));
    for (method, chunk) in [
        ("GET", "0\r\n\r\n"),
        ("GET", "2\r\nab\r\n0\r\n\r\n"),
        ("HEAD", "0\r\n\r\n"),
    ] {
        let (status, body) = raw_router_request(
            &address,
            &format!(
                "{method} /echo HTTP/1.1\r\nHost: shop.example\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{chunk}"
            ),
        );
        assert_eq!(status, 200, "{method} {chunk:?}: {body}");
        if method == "GET" && chunk.starts_with('2') {
            assert_eq!(body, "ab");
        }
    }
}

/// A Worker that reads its body to the end in the background and records how
/// that went, as `<path> complete|failed <bytes>` lines at `/outcomes`.
const BODY_READER: &str = r#"
    const outcomes = [];
    let released = false;
    const read = async (path, body) => {
      let bytes = 0;
      try {
        for await (const chunk of body) bytes += chunk.byteLength;
        outcomes.push(path + ' complete ' + bytes);
      } catch {
        outcomes.push(path + ' failed ' + bytes);
      }
      return bytes;
    };
    export default {
      async fetch(request, env, ctx) {
        const path = new URL(request.url).pathname;
        if (path === '/outcomes') return new Response(outcomes.join('\n'));
        if (path === '/release') { released = true; return new Response('released'); }
        if (path === '/held') while (!released) await scheduler.wait(20);
        const reading = read(path, request.body);
        ctx.waitUntil(reading);
        if (path !== '/early') return new Response(String(await reading));
        const { readable, writable } = new TransformStream();
        const writer = writable.getWriter();
        ctx.waitUntil((async () => {
          await writer.write(new TextEncoder().encode('started'));
          await reading;
          await writer.close();
        })().catch(() => {}));
        return new Response(readable);
      }
    };
"#;

fn commit_body_reader(daemon: &harness::Daemon) -> String {
    daemon.create_app("shop");
    daemon.commit_artifact(
        "shop",
        json!({
            "module": {"name": "worker.js", "content": BODY_READER},
            "config": {"compatibility_date": "2026-09-01"},
        }),
    );
    daemon.app_address("shop")
}

const CHUNKED_HEAD: &str =
    "HTTP/1.1\r\nHost: shop.example\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n";

#[test]
fn public_router_streams_a_body_without_a_length_at_the_workers_pace() {
    use std::io::Read as _;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MIB: usize = 1 << 20;
    const BODY_MIB: usize = 256;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = commit_body_reader(&daemon);

    let mut stream = TcpStream::connect(&address).unwrap();
    let timeout = Some(Duration::from_secs(60));
    stream.set_read_timeout(timeout).unwrap();
    stream.set_write_timeout(timeout).unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let client = thread::spawn({
        let sent = sent.clone();
        move || {
            write!(stream, "POST /held {CHUNKED_HEAD}").unwrap();
            let chunk = vec![7; MIB];
            for _ in 0..BODY_MIB {
                write!(stream, "{MIB:x}\r\n").unwrap();
                stream.write_all(&chunk).unwrap();
                stream.write_all(b"\r\n").unwrap();
                sent.fetch_add(1, Ordering::Relaxed);
            }
            stream.write_all(b"0\r\n\r\n").unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        }
    });
    // The Worker reads nothing yet, so the upload stalls once the buffers
    // between them are full, instead of piling up in the Instance.
    let mut last = 0;
    let accepted = wait_until("the upload stalls", Duration::from_secs(60), || {
        thread::sleep(Duration::from_secs(1));
        let now = sent.load(Ordering::Relaxed);
        let stalled = now == last;
        last = now;
        stalled.then_some(now)
    });
    assert!(
        accepted < BODY_MIB / 4,
        "the Instance took {accepted} MiB of a body its Worker had not read"
    );
    assert_eq!(http_get(&address, "/release"), (200, "released".into()));
    let response = client.join().unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.ends_with(&format!("\r\n\r\n{}", BODY_MIB * MIB)),
        "{response}"
    );

    // workerd cannot stream a GET body through, so the router holds a small one.
    const HELD: usize = 64 * 1024;
    for (bytes, status) in [(HELD, 200), (HELD + 1, 413)] {
        let request = format!(
            "GET /get {CHUNKED_HEAD}{bytes:x}\r\n{}\r\n0\r\n\r\n",
            "a".repeat(bytes)
        );
        assert_eq!(raw_router_request(&address, &request).0, status, "{bytes}");
    }
}

#[test]
fn public_router_never_ends_a_cut_off_body_as_if_it_were_complete() {
    use std::io::Read as _;
    use std::net::TcpStream;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            router_body_limit: Some(5),
            ..DaemonConfig::default()
        },
    );
    let address = commit_body_reader(&daemon);
    let outcome = |path: &str| {
        wait_until("the Worker's read settles", Duration::from_secs(10), || {
            let (_, outcomes) = http_get(&address, "/outcomes");
            let line = outcomes.lines().find(|line| line.starts_with(path))?;
            Some(line.to_owned())
        })
    };
    let post = |path: &str, chunks: &str| {
        raw_router_request(&address, &format!("POST {path} {CHUNKED_HEAD}{chunks}")).0
    };

    assert_eq!(post("/exact", "2\r\n12\r\n3\r\n345\r\n0\r\n\r\n"), 200);
    assert_eq!(outcome("/exact"), "/exact complete 5");
    assert_eq!(post("/over", "3\r\n123\r\n3\r\n456\r\n0\r\n\r\n"), 413);
    assert!(outcome("/over").starts_with("/over failed"));
    assert_eq!(post("/at-once", "6\r\n123456\r\n0\r\n\r\n"), 413);
    assert!(outcome("/at-once").starts_with("/at-once failed"));
    assert_eq!(post("/malformed", "3\r\n123\r\nnot a chunk\r\n"), 400);
    assert!(outcome("/malformed").starts_with("/malformed failed"));

    // Once the Worker has answered, the status is out: its response is cut too.
    let mut stream = TcpStream::connect(&address).unwrap();
    let timeout = Some(Duration::from_secs(10));
    stream.set_read_timeout(timeout).unwrap();
    stream.set_write_timeout(timeout).unwrap();
    write!(stream, "POST /early {CHUNKED_HEAD}3\r\n123\r\n").unwrap();
    let mut response = Vec::new();
    let mut buffer = [0; 1024];
    while !String::from_utf8_lossy(&response).contains("started") {
        let read = stream.read(&mut buffer).unwrap();
        assert_ne!(read, 0, "{}", String::from_utf8_lossy(&response));
        response.extend_from_slice(&buffer[..read]);
    }
    stream.write_all(b"3\r\n456\r\n").unwrap();
    // The connection may end in a reset, which is as good a cut as any.
    let _ = stream.read_to_end(&mut response);
    let response = String::from_utf8(response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(!response.ends_with("0\r\n\r\n"), "{response}");
    assert!(outcome("/early").starts_with("/early failed"));

    // So is the body of a client that goes away halfway through.
    let mut stream = TcpStream::connect(&address).unwrap();
    write!(stream, "POST /gone {CHUNKED_HEAD}3\r\n123\r\n").unwrap();
    thread::sleep(Duration::from_millis(200));
    drop(stream);
    assert!(outcome("/gone").starts_with("/gone failed"));
}

/// What a Worker that passes its body on hands the next one when the body is cut
/// off. ADR 0026 documents each of these: workerd keeps the failure when the
/// client declared a length or the stream goes over RPC, and loses it when
/// `fetch` forwards a body without a length. Should that last case start to
/// fail as well, drop the exception from the ADR.
#[test]
fn public_router_cut_off_body_reaches_the_next_worker_as_documented() {
    use std::net::TcpStream;

    const WORKER: &str = r#"
        import { DurableObject } from 'cloudflare:workers';
        const outcomes = [];
        const read = async (path, body) => {
          let bytes = 0;
          try {
            for await (const chunk of body) bytes += chunk.byteLength;
            outcomes.push(path + ' complete ' + bytes);
          } catch {
            outcomes.push(path + ' failed');
          }
        };
        const handle = async (request, ctx) => {
          const { pathname } = new URL(request.url);
          if (request.method === 'GET') return new Response(outcomes.join('\n'));
          const reading = read(pathname, request.body);
          ctx.waitUntil(reading);
          await reading;
          return new Response('read');
        };
        export class Reader extends DurableObject {
          fetch(request) { return handle(request, this.ctx); }
          read(path, body) { return read(path, body); }
        }
        export default {
          async fetch(request, env, ctx) {
            const { pathname } = new URL(request.url);
            const callee = pathname.split('/')[1];
            if (callee === 'worker' || !env.OTHER) return handle(request, ctx);
            if (callee === 'service') return env.OTHER.fetch(request);
            const object = env.READER.get(env.READER.idFromName('reader'));
            if (callee === 'object' || request.method === 'GET') return object.fetch(request);
            await object.read(pathname, request.body);
            return new Response('read');
          }
        };
    "#;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            router_body_limit: Some(5),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let other = daemon.stage(json!({
        "module": {"name": "worker.js", "content": WORKER},
        "config": {"compatibility_date": "2026-09-01"},
    }));
    // Its Assets service sits between the router and this Worker.
    let shop = daemon.stage(json!({
        "module": {"name": "worker.js", "content": WORKER},
        "assets": [stage_asset(&daemon, "hello.txt", b"hello")],
        "config": {
            "compatibility_date": "2026-09-01",
            "assets": {},
            "durable_objects": {"bindings": [{"name": "READER", "class_name": "Reader"}]},
            "migrations": [{"tag": "v1", "new_sqlite_classes": ["Reader"]}],
            "services": [{"binding": "OTHER", "service": "other"}],
        },
    }));
    let (status, result) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [
                {"artifact": other, "script": "other"},
                {"artifact": shop, "script": "shop"},
            ],
        })),
    );
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let address = daemon.app_address("shop");

    for (callee, undeclared) in [
        ("worker", "failed"),
        ("rpc", "failed"),
        ("object", "complete 3"),
        ("service", "complete 3"),
    ] {
        let outcome = |case: &str| {
            let path = format!("/{callee}/{case} ");
            wait_until("the body's read settles", Duration::from_secs(10), || {
                let (_, outcomes) = http_get(&address, &format!("/{callee}/outcomes"));
                let line = outcomes.lines().find_map(|line| line.strip_prefix(&path))?;
                Some(line.to_owned())
            })
        };
        let post = |case: &str, chunks: &str| {
            let request = format!("POST /{callee}/{case} {CHUNKED_HEAD}{chunks}");
            raw_router_request(&address, &request).0
        };
        let exact = post("exact", "2\r\n12\r\n3\r\n345\r\n0\r\n\r\n");
        assert_eq!(exact, 200, "{callee}");
        assert_eq!(outcome("exact"), "complete 5", "{callee}");
        assert_eq!(post("over", "3\r\n123\r\n3\r\n456\r\n0\r\n\r\n"), 413);
        assert_eq!(outcome("over"), undeclared, "{callee}");

        // A client that goes away halfway through.
        let leave = |request: String| {
            let mut stream = TcpStream::connect(&address).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(200));
        };
        leave(format!("POST /{callee}/gone {CHUNKED_HEAD}3\r\n123\r\n"));
        assert_eq!(outcome("gone"), undeclared, "{callee}");
        leave(format!(
            "POST /{callee}/declared HTTP/1.1\r\nHost: shop.example\r\nContent-Length: 5\r\n\r\n123"
        ));
        assert_eq!(outcome("declared"), "failed", "{callee}");
    }
}

#[test]
fn public_router_resolves_exact_hosts_before_service_labels_and_default() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let public = FakePublic::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            public: Some(public.config(&["example.test"])),
            env: vec![("PATH".into(), public.path())],
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let label = daemon.stage(greeter("service"));
    let exact = daemon.stage(greeter("exact"));
    let fallback = daemon.stage(greeter("default"));
    let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(json!({
        "defaultScript": "shop",
        "workers": [
            {"artifact": fallback, "script": "shop"},
            {"artifact": label, "script": "service", "service": {}},
            {"artifact": exact, "script": "exact", "public": {"hostnames": ["service.example.test"]}},
        ],
    })));
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(result["artifact"], fallback);
    assert_eq!(view["artifact"], fallback);
    let address = format!("127.0.0.1:{}", view["port"]);
    for (host, expected) in [
        ("SeRvIcE.example.test.:443", "exact"),
        ("service.tailnet", "service"),
        ("exact.tailnet", "default"),
        ("elsewhere.example", "default"),
    ] {
        let response = raw_router_request(
            &address,
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        );
        assert_eq!(response, (200, expected.into()), "{host}");
    }
}

#[test]
fn public_router_authorizes_the_selected_worker_and_isolates_access_headers() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let public = FakePublic::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            public: Some(public.config(&["example.test"])),
            env: vec![("PATH".into(), public.path())],
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let stage = |script: &str| {
        daemon.stage(json!({
            "module": {"name": "access.js", "content": format!(r#"
            export default {{ fetch(request) {{
                const email = request.headers.get('Cf-Access-Authenticated-User-Email');
                const jwt = request.headers.get('Cf-Access-Jwt-Assertion');
                return new Response('{script} ' + email + ' ' + jwt);
            }} }};
        "#)},
            "config": {"compatibility_date": "2026-09-01"},
        }))
    };
    let open = stage("open");
    let gated = stage("shop");
    let policy = json!({"version": 1, "policies": [
        {"include": [{"kind": "emailDomain", "value": "example.org"}], "require": [],
         "exclude": [{"kind": "email", "value": "denied@example.org"}]},
        {"include": [{"kind": "capService", "value": "ci"}], "require": [], "exclude": []},
    ]})
    .to_string();
    let digest: String = Sha256::digest(policy.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut commit = json!({
        "defaultScript": "shop",
        "workers": [
            {"artifact": open, "script": "open", "service": {}},
            {"artifact": gated, "script": "shop", "public": {"hostnames": ["open.example.test"]},
             "access": {"version": 1, "digest": digest, "policyCount": 2, "requiresCaps": true}},
        ],
    });
    let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(commit.clone()));
    assert_eq!(status, 400, "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("missing compiled policy IR")
    );
    commit["workers"][1]["access"]["policy"] = json!(policy);
    let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    if harness::sandbox_mode() != "landlock" {
        assert_eq!(status, 409, "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("requires the Landlock sandbox")
        );
        eprintln!("No Landlock; verified refusal, not gated fetch dispatch");
        return;
    }
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", view["port"]);
    let spoof = "Cf-Access-Authenticated-User-Email: fake@example.org\r\nCf-Access-Jwt-Assertion: not-a-jwt\r\n";
    let get = |host: &str, headers: &str| {
        raw_router_request(
            &address,
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{spoof}{headers}\r\n"),
        )
    };
    assert_eq!(
        get(
            "open.tailnet",
            "Tailscale-User-Login: Alice@EXAMPLE.ORG\r\n"
        ),
        (200, "open null null".into())
    );
    assert_eq!(get("open.example.test", "").0, 403);
    assert_eq!(
        get(
            "open.example.test",
            "Tailscale-User-Login:\r\nTailscale-App-Capabilities:\r\nTailscale-Funnel-Request:\r\n"
        )
        .0,
        403
    );
    assert_eq!(get("unmatched.example.test", "").0, 403);
    assert_eq!(
        get(
            "open.example.test",
            "Tailscale-User-Login: denied@example.org\r\n"
        )
        .0,
        403
    );
    assert_eq!(
        get(
            "open.example.test",
            "Tailscale-User-Login: Alice@EXAMPLE.ORG\r\n"
        ),
        (200, "shop Alice@EXAMPLE.ORG null".into())
    );
    let capability = |worker| {
        format!(
            "Tailscale-App-Capabilities: {}\r\n",
            json!({
                "organism.dev/cap/access": [{"v": 1, "app": "shop", "worker": worker, "service": "ci"}],
            })
        )
    };
    assert_eq!(get("open.example.test", &capability("open")).0, 403);
    assert_eq!(
        get("open.example.test", &capability("shop")),
        (200, "shop null null".into())
    );
    assert_eq!(get("open.example.test", "Tailscale-App-Capabilities: {\"organism.dev/cap/access\":[],\"organism.dev/cap/access\":[{\"v\":1,\"app\":\"shop\",\"worker\":\"shop\",\"service\":\"ci\"}]}\r\n").0, 403);
}

#[test]
fn bundled_cron_dispatches_to_each_declaring_worker() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let stage = |script: &str| {
        daemon.stage(json!({
            "module": {"name": "worker.js", "content": format!(r#"
            export default {{
              async fetch(request, env) {{
                return new Response(await env.CACHE.get('{script}') ?? 'pending');
              }},
              async scheduled(event, env) {{ await env.CACHE.put('{script}', event.cron); }},
            }};
        "#)},
            "config": {
                "compatibility_date": "2026-09-01",
                "kv_namespaces": [{"binding": "CACHE", "id": "cron-test"}],
                "triggers": {"crons": ["* * * * *"]},
            },
        }))
    };
    let other = stage("other");
    let shop = stage("shop");
    let (status, result) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [
                {"artifact": other, "script": "other", "service": {}},
                {"artifact": shop, "script": "shop"},
            ],
        })),
    );
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    let (_, view) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", view["port"]);
    let read = |host| {
        raw_router_request(
            &address,
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        )
    };
    wait_until(
        "both Workers' scheduled handlers",
        Duration::from_secs(75),
        || {
            (["other.tailnet", "default.tailnet"]
                .into_iter()
                .all(|host| read(host) == (200, "* * * * *".into())))
            .then_some(())
        },
    );
}

fn stage_asset(daemon: &harness::Daemon, path: &str, body: &[u8]) -> Value {
    let digest: String = Sha256::digest(body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (status, response) =
        daemon.request_bytes("PUT", &format!("/artifacts/assets/{digest}"), body);
    assert_eq!(status, 204, "{response}");
    json!({"path": path, "sha256": digest, "size": body.len()})
}

#[test]
fn asset_directives_apply_on_first_commit_roll_and_empty_disk_restore() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let redirects = stage_asset(&daemon, "_redirects", b"/former /hello.txt 302\n");
    let asset = stage_asset(&daemon, "hello.txt", b"hello from assets");
    let header_one = b"/hello.txt\n  X-Organism: one\n";
    let header_two = b"/hello.txt\n  X-Organism: two\n";
    let headers = stage_asset(&daemon, "_headers", header_one);
    // A directive and an ordinary asset can refer to the same staged body.
    let mut copy = headers.clone();
    copy["path"] = json!("ordinary.txt");
    let nested = stage_asset(&daemon, "nested/_headers", b"ordinary nested asset");
    let mut artifact = json!({
        "config": {"compatibility_date": "2026-09-01", "assets": {}},
        "assets": [asset, headers, redirects, copy, nested],
    });
    let check = |address: &str, expected| {
        let get = |path| {
            harness::try_http_get(address, address, path, Some(Duration::from_secs(5))).unwrap()
        };
        let hello = get("/hello.txt");
        assert_eq!(hello.status, 200);
        assert_eq!(hello.body, "hello from assets");
        assert_eq!(hello.header("x-organism"), Some(expected));
        let redirect = get("/former");
        assert_eq!(redirect.status, 302);
        assert_eq!(redirect.header("location"), Some("/hello.txt"));
        for path in ["/_headers", "/_redirects"] {
            assert_eq!(get(path).status, 404, "{path}");
        }
        assert!(get("/ordinary.txt").body.as_bytes() == header_one);
        assert_eq!(get("/nested/_headers").body, "ordinary nested asset");
    };
    daemon.create_app("shop");
    daemon.commit_artifact("shop", artifact.clone());
    let first = daemon.request("GET", "/apps/shop", None).1;
    check(&format!("127.0.0.1:{}", first["port"]), "one");

    artifact["assets"][1] = stage_asset(&daemon, "_headers", header_two);
    daemon.commit_artifact("shop", artifact);
    let rolled = daemon.request("GET", "/apps/shop", None).1;
    assert_eq!(rolled["instances"][0]["generation"], 1);
    assert_ne!(rolled["version"], first["version"]);
    check(&format!("127.0.0.1:{}", rolled["port"]), "two");

    drop(daemon);
    let restored = harness.daemon(&bucket);
    let view = wait_until(
        "the restored asset Instance",
        Duration::from_secs(12),
        || {
            let view = restored.request("GET", "/apps/shop", None).1;
            view["instances"][0]["pid"].is_u64().then_some(view)
        },
    );
    assert_eq!(view["version"], rolled["version"]);
    assert_eq!(view["instances"][0]["generation"], 1);
    check(&format!("127.0.0.1:{}", view["port"]), "two");
}

#[test]
fn invalid_directive_bodies_leave_the_accepted_instance_running_before_a_stop_first_roll() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let route = "/apps/shop/commit";
    let record = "_organism/apps/shop.json";
    let original = daemon.stage(greeter("original"));
    let member = daemon.stage(greeter("member"));
    let commit = |artifact, script, other: &str| {
        daemon.request(
            "POST",
            route,
            Some(json!({"defaultScript": "shop", "workers": [
                {"script": "shop", "artifact": artifact},
                {"script": script, "artifact": other},
            ]})),
        )
    };
    let (status, response) = commit(original, "former", &member);
    assert_eq!(status, 200, "{response}");
    let accepted = bucket.get(record).unwrap();
    let current = || daemon.request("GET", "/apps/shop", None).1;
    let old = current();
    let address = format!("127.0.0.1:{}", old["port"]);
    let stage = |directive| {
        daemon.stage(json!({
            "config": {"compatibility_date": "2026-09-01", "assets": {}},
            "assets": [directive],
        }))
    };
    let refuses = |artifact, other: &str| {
        // Replacing the member service makes this a stop-first Roll if it gets to launch.
        let (status, response) = commit(artifact, "replacement", other);
        assert_eq!(status, 500, "{response}");
        assert!(!response.to_string().contains("directive-canary"));
        assert!(!daemon.logs().contains("directive-canary"));
        let now = current();
        assert_eq!(now["instances"][0]["pid"], old["instances"][0]["pid"]);
        assert_eq!(
            now["instances"][0]["generation"],
            old["instances"][0]["generation"]
        );
        assert_eq!(now["port"], old["port"]);
        assert_eq!(bucket.get(record).as_deref(), Some(accepted.as_str()));
        assert_eq!(http_get(&address, "/"), (200, "original".into()));
        response
    };

    let invalid_utf8 = stage_asset(&daemon, "_headers", b"# directive-canary \xff\n");
    refuses(stage(invalid_utf8), &member);

    let body = b"# directive-canary\n";
    let directive = stage_asset(&daemon, "_redirects", body);
    let key = format!(
        "_organism/artifacts/assets/{}",
        directive["sha256"].as_str().unwrap()
    );
    let mut ordinary = directive.clone();
    ordinary["path"] = json!("ordinary.txt");
    let ordinary = stage(ordinary);
    let artifact = stage(directive);
    for corrupt in [
        "!".repeat(body.len()),
        "short".into(),
        "x".repeat(100 * 1024 + 1),
    ] {
        bucket.put(&key, &corrupt);
        refuses(artifact.clone(), &member);
    }
    // The first Worker references the same digest as a normal asset. Its GET
    // must reject the oversized metadata, not buffer the body and reject its hash.
    let response = refuses(ordinary, &artifact);
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("staged object size"),
        "{response}"
    );

    let access = std::env::var("ORGANISM_TEST_S3_ACCESS_KEY_ID").unwrap();
    let secret = std::env::var("ORGANISM_TEST_S3_SECRET_ACCESS_KEY").unwrap();
    assert!(bucket.allows(&access, &secret, harness::KeyAccess::Delete, &key));
    assert!(bucket.get(&key).is_none());
    refuses(artifact, &member);
}

#[test]
fn first_commit_routes_assets_without_an_env_binding() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let body = b"binding-free asset";
    let digest: String = Sha256::digest(body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (status, response) =
        daemon.request_bytes("PUT", &format!("/artifacts/assets/{digest}"), body);
    assert_eq!(status, 204, "{response}");
    for module in [false, true] {
        let app = if module { "mixed" } else { "site" };
        daemon.create_app(app);
        let mut artifact = json!({
            "config": { "compatibility_date": "2026-09-01", "assets": {} },
            "assets": [{ "path": "hello.txt", "sha256": digest, "size": body.len() }],
        });
        if module {
            artifact["module"] = json!({ "name": "worker.js", "content":
                "export default { fetch(request, env) { return new Response(String('ASSETS' in env)); } };" });
        }
        daemon.commit_artifact(app, artifact);
        let (_, running) = daemon.request("GET", &format!("/apps/{app}"), None);
        let address = format!("127.0.0.1:{}", running["port"]);
        assert_eq!(
            http_get(&address, "/hello.txt"),
            (200, "binding-free asset".into())
        );
        if module {
            assert_eq!(http_get(&address, "/worker"), (200, "false".into()));
        }
    }
}

#[test]
fn memory_only_update_rolls_the_committed_instance_and_can_return_to_automatic() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", json!({
        "module": { "name": "worker.js", "content": "export default { fetch() { return new Response('ok'); } };" },
        "config": { "compatibility_date": "2026-09-01" },
    }));
    let (_, first) = daemon.request("GET", "/apps/shop", None);
    let mut previous = first.clone();
    for memory in [json!(192), Value::Null] {
        let (status, rolled) =
            daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": memory })));
        assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
        assert_eq!(rolled["memoryMb"], memory, "{rolled}");
        assert_eq!(rolled["version"], first["version"], "{rolled}");
        assert_ne!(
            rolled["instances"][0]["pid"], previous["instances"][0]["pid"],
            "{rolled}"
        );
        assert!(!process_alive(
            previous["instances"][0]["pid"].as_u64().unwrap() as u32
        ));
        let addr = format!("127.0.0.1:{}", rolled["port"]);
        assert_eq!(http_get(&addr, "/"), (200, "ok".into()));
        previous = rolled;
    }
}

#[test]
fn first_commit_uses_the_artifact_database_identity_not_the_binding_alias() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let reader = |alias: &str, name: &str| {
        daemon.stage(json!({
            "module": { "name": "worker.js", "content": format!(r#"
                export default {{ async fetch(request, env) {{
                    const db = env.{alias};
                    await db.exec('CREATE TABLE IF NOT EXISTS items (name TEXT)');
                    return Response.json((await db.prepare('SELECT name FROM items').all()).results);
                }} }};
            "#) },
            "config": {
                "compatibility_date": "2026-09-01",
                "d1_databases": [{ "binding": alias, "database_name": name }],
            },
        }))
    };
    let reports = reader("REPORTS", "main");
    let isolated = reader("DB", "isolated");
    let shop = daemon.stage(json!({
        "module": { "name": "worker.js", "content": r#"
            export default { async fetch(request, env) {
                const path = new URL(request.url).pathname;
                if (path === '/reports') return env.REPORTS.fetch(request);
                if (path === '/isolated') return env.ISOLATED.fetch(request);
                if (path === '/explicit') {
                    return Response.json((await env.EXPLICIT.prepare('SELECT name FROM items').all()).results);
                }
                await env.DB.exec('CREATE TABLE items (name TEXT)');
                await env.DB.prepare('INSERT INTO items VALUES (?)').bind('main only').run();
                return new Response('inserted');
            } };
        "# },
        "config": {
            "compatibility_date": "2026-09-01",
            "d1_databases": [
                { "binding": "DB", "database_name": "main" },
                { "binding": "EXPLICIT", "database_name": "display-name", "database_id": "main", "preview_database_id": "preview" },
            ],
            "services": [{ "binding": "REPORTS", "service": "reports" }, { "binding": "ISOLATED", "service": "isolated" }],
        },
    }));
    let (status, response) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "defaultScript": "shop",
            "workers": [
                { "script": "reports", "artifact": reports },
                { "script": "isolated", "artifact": isolated },
                { "script": "shop", "artifact": shop },
            ],
        })),
    );
    assert_eq!(status, 200, "{response}\n{}", daemon.logs());
    let (_, running) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", running["port"]);
    assert_eq!(http_get(&address, "/insert"), (200, "inserted".into()));
    assert_eq!(
        http_get(&address, "/reports"),
        (200, r#"[{"name":"main only"}]"#.into())
    );
    assert_eq!(http_get(&address, "/isolated"), (200, "[]".into()));
    assert_eq!(
        http_get(&address, "/explicit"),
        (200, r#"[{"name":"main only"}]"#.into())
    );
}

#[test]
fn first_commit_refuses_unsettled_or_invalid_class_migrations_before_launch() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let original = bucket.get("_organism/apps/shop.json").unwrap();
    for (migration, diagnostic) in [
        (
            json!({ "renamed_classes": [{ "from": "Old", "to": "Counter" }] }),
            "not recorded in the Registry",
        ),
        (
            json!({ "transferred_classes": [{ "from": "Old", "from_script": "elsewhere", "to": "Counter" }] }),
            "not recorded in the Registry",
        ),
        (
            json!({ "renamed_classes": [{ "from": "Old", "to": "Unbound" }] }),
            "not hosted",
        ),
        (
            json!({ "transferred_classes": [{ "from": "Old", "to": "Counter" }] }),
            "from_script",
        ),
        (json!({ "deleted_classes": ["Old"] }), "deleted_classes"),
        (json!({ "unknown_step": ["Counter"] }), "unknown_step"),
    ] {
        let mut artifact = counter();
        artifact["config"]["migrations"][0]
            .as_object_mut()
            .unwrap()
            .extend(migration.as_object().unwrap().clone());
        let id = daemon.stage(artifact);
        let (status, response) =
            daemon.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id)));
        assert_eq!(status, 400, "{response}\n{}", daemon.logs());
        assert!(
            response["error"].as_str().unwrap().contains(diagnostic),
            "{response}"
        );
        assert_eq!(bucket.get("_organism/apps/shop.json").unwrap(), original);
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
    }
}

#[test]
fn first_commit_serves_a_worker_and_durable_object_across_an_empty_disk_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);

    let app = daemon.create_app("idle");
    assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
    assert!(app["version"].is_null(), "{app}");
    assert!(app["workers"].as_array().unwrap().is_empty(), "{app}");

    let record: Value = serde_json::from_str(
        &bucket
            .get("_organism/apps/idle.json")
            .expect("Registry record"),
    )
    .expect("valid Registry record");
    assert_eq!(record["runtime"], "workerd", "{record}");
    assert!(record["version"].is_null(), "{record}");
    assert!(record["deployed"].is_null(), "{record}");

    let mut artifact = counter();
    let worker = artifact["module"]["content"].as_str().unwrap();
    artifact["module"]["content"] = json!(worker
        .replace(
            "    const name =",
            "    if (new URL(request.url).pathname === '/hello') return new Response(env.GREETING);\n    const name =",
        )
        .replace(
            "const n = ((await this.state.storage.get(\"n\")) ?? 0) + 1;\n    await this.state.storage.put(\"n\", n);",
            r#"const sql = this.state.storage.sql;
    sql.exec('CREATE TABLE IF NOT EXISTS counts (n INTEGER)');
    const n = sql.exec('SELECT count(*) AS n FROM counts').one().n + 1;
    sql.exec('INSERT INTO counts VALUES (?)', n);"#,
        ));
    let id = daemon.stage(artifact);
    let mut commit = only_worker("idle", &id);
    commit["vars"] = json!({ "GREETING": "hello from workerd" });
    let (status, committed) = daemon.request("POST", "/apps/idle/commit", Some(commit.clone()));
    assert_eq!(status, 200, "{committed}\n{}", daemon.logs());

    // An Instance reads as ready only once organismd's sampler has probed it.
    let ready = |daemon: &harness::Daemon| {
        wait_until("a ready Instance", Duration::from_secs(10), || {
            let (status, app) = daemon.request("GET", "/apps/idle", None);
            assert_eq!(status, 200, "{app}");
            assert_eq!(app["startError"], Value::Null, "{app}\n{}", daemon.logs());
            (app["instances"][0]["ready"] == true).then_some(app)
        })
    };
    let running = ready(&daemon);
    assert!(!committed["version"].as_str().unwrap().is_empty());
    assert_eq!(running["version"], committed["version"]);
    assert_eq!(
        running["instances"].as_array().unwrap().len(),
        1,
        "{running}"
    );
    let node = &running["instances"][0];
    let pid = node["pid"].as_u64().unwrap() as u32;
    assert!(process_alive(pid));
    assert_eq!(node["running"], true, "{node}");
    if harness::sandbox_mode() == "landlock" {
        assert_eq!(node["sandboxed"], true, "{node}");
        assert_eq!(process_no_new_privs(pid), Some(true), "{node}");
    }
    let address = format!("127.0.0.1:{}", running["port"]);
    assert_eq!(
        http_get(&address, "/hello"),
        (200, "hello from workerd".into())
    );
    assert_eq!(http_get(&address, "/count?name=a"), (200, "1".into()));

    let stored = bucket.get("_organism/apps/idle.json").unwrap();
    let record: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(record["version"], committed["version"]);
    assert_eq!(record["artifact"], id);
    assert_eq!(record["port"], running["port"]);
    assert_eq!(record["generation"], 0);
    assert!(record["deployed"].is_object(), "{record}");
    assert_eq!(
        record["classKeys"]["4:idle:Counter"],
        "cells:v1:4:idle:Counter"
    );

    daemon.create_app("uncommitted");
    assert!(daemon.stop().success(), "{}", daemon.logs());
    assert!(
        !process_alive(pid),
        "workerd PID {pid} survived daemon shutdown"
    );
    let restored = harness.daemon(&bucket);
    assert_ne!(restored.data_dir, daemon.data_dir);
    let app = ready(&restored);
    assert_eq!(app["version"], committed["version"], "{app}");
    if harness::sandbox_mode() == "landlock" {
        let node = &app["instances"][0];
        assert_eq!(node["sandboxed"], true, "{node}");
        assert_eq!(
            process_no_new_privs(node["pid"].as_u64().unwrap() as u32),
            Some(true)
        );
    }
    let address = format!("127.0.0.1:{}", app["port"]);
    assert_eq!(
        http_get(&address, "/hello"),
        (200, "hello from workerd".into())
    );
    assert_eq!(http_get(&address, "/count?name=a"), (200, "2".into()));
    assert_eq!(bucket.get("_organism/apps/idle.json").unwrap(), stored);
    let (_, idle) = restored.request("GET", "/apps/uncommitted", None);
    assert_eq!(idle["startError"], Value::Null, "{idle}");
    assert_eq!(idle["version"], Value::Null, "{idle}");
    assert!(idle["instances"].as_array().unwrap().is_empty(), "{idle}");
}

#[test]
fn routed_commit_roll_overlaps_until_registry_ack_and_hands_off_the_live_object() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let public = FakePublic::default();
    let boot = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                public: Some(public.config(&["example.test"])),
                env: vec![("PATH".into(), public.path())],
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = boot();
    daemon.create_app("shop");
    let default = daemon.stage(counter());
    let mut commit = json!({
        "defaultScript": "shop",
        "workers": [
            {"script": "shop", "artifact": default},
            {"script": "catalog", "artifact": daemon.stage(greeter("old catalog")),
             "public": {"hostnames": ["old.example.test"]}},
        ],
    });
    let fetch = |address: &str, host: &str| {
        raw_router_request(
            address,
            &format!("GET /hello HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        )
    };
    let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(commit.clone()));
    assert_eq!(status, 200, "{result}\n{}", daemon.logs());
    assert_eq!(result["artifact"], default);
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let port = old["port"].as_u64().unwrap() as u16;
    let pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let old_addr = format!("127.0.0.1:{port}");
    let new_addr = format!("127.0.0.1:{}", port + 2);
    assert_eq!(http_get(&old_addr, "/count?name=a"), (200, "1".into()));
    wait_until("old route", Duration::from_secs(10), || {
        (pingap_routes(&daemon.data_dir).get("old.example.test") == Some(&old_addr)).then_some(())
    });
    commit["workers"][1]["public"] = json!({"hostnames": ["new.example.test"]});
    commit["workers"][1]["artifact"] = json!(daemon.stage(greeter("new catalog")));
    let key = "_organism/apps/shop.json";
    let original = bucket.get(key).unwrap();
    // A malformed gated replacement may not change the acknowledged exposure.
    let mut invalid = commit.clone();
    invalid["workers"][1]["access"] = json!({
        "version": 1, "digest": "0".repeat(64), "policyCount": 1, "requiresCaps": false,
        "policy": r#"{"version":1,"policies":[{"include":[{"kind":"email","value":"test@example.org"}],"require":[],"exclude":[]}]}"#,
    });
    let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(invalid));
    assert_eq!(status, 400, "{result}");
    assert!(result["error"].as_str().unwrap().contains("does not match"));
    let predicate = r#"{"kind":"email","value":"test@example.org"}"#;
    let clause = format!(r#"{{"include":[{predicate}],"require":[],"exclude":[]}}"#);
    for policy in [
        format!(r#"[1,[{clause}]]"#),
        format!(r#"{{"version":1,"policies":[[[{predicate}],[],[]]]}}"#),
        format!(
            r#"{{"version":1,"policies":[{{"include":[{{"kind":"group","clause":[[{predicate}],[],[]]}}],"require":[],"exclude":[]}}]}}"#
        ),
        format!(r#"{{"version":1,"version":1,"policies":[{clause}]}}"#),
    ] {
        let mut invalid = commit.clone();
        let digest: String = Sha256::digest(policy.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        invalid["workers"][1]["access"] = json!({
            "version": 1, "digest": digest, "policyCount": 1, "requiresCaps": false,
            "policy": policy,
        });
        let (status, result) = daemon.request("POST", "/apps/shop/commit", Some(invalid));
        assert_eq!(status, 400, "{policy}: {result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("malformed policy IR")
        );
    }
    assert_eq!(bucket.get(key).unwrap(), original);
    assert!(process_alive(pid));
    assert_eq!(
        fetch(&old_addr, "old.example.test"),
        (200, "old catalog".into())
    );
    // SeaweedFS has stored the Roll, but the daemon has not acknowledged it yet.
    proxy.hold_first_response_matching(&format!("PUT /{}/{key}", bucket.name));
    let pending_record = thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", "/apps/shop/commit", Some(commit)));
        wait_until("the Roll Registry ACK", Duration::from_secs(12), || {
            proxy.holding_response().then_some(())
        });
        let pending_record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
        assert_eq!(pending_record["generation"], 1);
        assert_eq!(pending_record["port"], port + 2);
        assert_eq!(pending_record["artifact"], default);
        assert!(process_alive(pid));
        let pending = pingap_routes(&daemon.data_dir);
        assert_eq!(pending.get("old.example.test"), Some(&old_addr));
        assert!(!pending.contains_key("new.example.test"));
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        assert_eq!(app["port"], port);
        assert_eq!(app["roll"]["state"], "rolling", "{app}");
        assert_eq!(
            app["roll"]["overcommitMb"],
            Harness::memory_budget_mb(),
            "{app}"
        );
        assert!(app["instances"][0]["cgroup"].is_null(), "{app}");
        let still_old = fetch(&pending["old.example.test"], "old.example.test");
        let candidate_catalog = fetch(&new_addr, "new.example.test");
        // Only the old Instance owns this object. This call crosses the peer socket.
        let through_candidate = http_get(&new_addr, "/count?name=a");
        proxy.forward_held_response();
        let (status, result) = roll.join().unwrap();
        assert_eq!(status, 200, "{result}\n{}", daemon.logs());
        assert_eq!(result["artifact"], default);
        assert_eq!(still_old, (200, "old catalog".into()));
        assert_eq!(candidate_catalog, (200, "new catalog".into()));
        assert_eq!(through_candidate, (200, "2".into()));
        pending_record
    });
    assert!(!process_alive(pid));
    let routes = pingap_routes(&daemon.data_dir);
    assert_eq!(routes.get("new.example.test"), Some(&new_addr));
    assert!(!routes.contains_key("old.example.test"));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert_eq!(record, pending_record);
    assert_eq!(app["port"], record["port"]);
    assert_eq!(app["artifact"], default);
    assert_eq!(
        fetch(&routes["new.example.test"], "new.example.test"),
        (200, "new catalog".into())
    );
    assert_eq!(fetch(&new_addr, "old.example.test"), (200, "1".into()));
    assert!(app["roll"].is_null(), "{app}");
    assert_eq!(http_get(&new_addr, "/count?name=a"), (200, "3".into()));
    assert!(daemon.stop().success());
    let restored = boot();
    let (_, app) = restored.request("GET", "/apps/shop", None);
    assert_eq!(app["artifact"], default);
    assert_eq!(app["version"], record["version"]);
    let target = wait_until("restored routed ingress", Duration::from_secs(10), || {
        let routes = pingap_routes(&restored.data_dir);
        assert!(!routes.contains_key("old.example.test"));
        routes.get("new.example.test").cloned()
    });
    assert_eq!(
        fetch(&target, "new.example.test"),
        (200, "new catalog".into())
    );
    assert_eq!(http_get(&target, "/count?name=a"), (200, "4".into()));
}

#[test]
fn native_secret_rotation_keeps_both_sets_until_the_predecessor_is_reaped() {
    use age::secrecy::ExposeSecret as _;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate();
    let boot = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                secrets_identity: Some(identity.to_string().expose_secret().to_owned()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = boot();
    daemon.create_app("rotation");
    let artifact = daemon.stage(json!({
        "module": { "name": "worker.js", "content": "export default { fetch(_, env) { return new Response(env.TOKEN); } };" },
        "config": { "compatibility_date": "2026-09-01" },
    }));
    let request = |text: &str| {
        let mut commit = only_worker("rotation", &artifact);
        commit["secrets"] = json!({"rotation": {"TOKEN": {"type": "secret_text", "text": text}}});
        commit
    };
    let first = "synthetic-old-binding";
    let second = "synthetic-new-binding";
    let app_url = "/apps/rotation";
    let commit_url = "/apps/rotation/commit";
    let registry = "_organism/apps/rotation.json";
    let registry_put = format!("PUT /{}/{registry}", bucket.name);
    let prefix = "_organism/secrets/rotation";
    let stored = || {
        let bytes = bucket.get(registry).unwrap();
        assert!(!bytes.contains(first) && !bytes.contains(second));
        serde_json::from_str::<Value>(&bytes).unwrap()
    };
    let set_key = |record: &Value| {
        format!(
            "{prefix}/{}/sets/{}.age",
            record["created"],
            record["secretSet"].as_str().unwrap()
        )
    };
    let assert_binding = |port, value: &str| {
        assert_eq!(
            http_get(&format!("127.0.0.1:{port}"), "/"),
            (200, value.into())
        );
    };
    let (status, original) = daemon.request("POST", commit_url, Some(request(first)));
    assert_eq!(status, 200, "{original}\n{}", daemon.logs());
    let initial = stored();
    let initial_key = set_key(&initial);
    let initial_ciphertext = bucket.get(&initial_key).unwrap();
    let (status, rolled) = daemon.request("PATCH", app_url, Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    assert_eq!(rolled["version"], original["version"]);
    assert_eq!(set_key(&stored()), initial_key);
    assert_eq!(
        bucket.get(&initial_key).as_deref(),
        Some(initial_ciphertext.as_str())
    );
    assert_eq!(bucket.keys(prefix), [initial_key.as_str()]);
    let (_, old) = daemon.request("GET", app_url, None);
    let old_port = old["port"].as_u64().unwrap();
    let old_pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let old_record = stored();
    let old_key = set_key(&old_record);
    let old_ciphertext = bucket.get(&old_key).unwrap();
    assert_binding(old_port, first);

    proxy.refuse_first_matching(&registry_put);
    let (status, refusal) = daemon.request("POST", commit_url, Some(request(second)));
    assert_eq!(status, 500, "{refusal}");
    assert_eq!(stored()["secretSet"], old_record["secretSet"]);
    assert_eq!(
        daemon.request("GET", app_url, None).1["instances"][0]["pid"],
        old_pid
    );
    assert_binding(old_port, first);
    assert_eq!(
        bucket.keys(prefix),
        [old_key.as_str()],
        "refused set was not discarded"
    );

    // SeaweedFS has already applied the candidate record, but organismd
    // has not received its acknowledgement and still publishes the old Slot.
    proxy.hold_first_response_matching(&registry_put);
    let new_key = thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", commit_url, Some(request(second))));
        wait_until(
            "the replacement Registry ACK",
            Duration::from_secs(12),
            || proxy.holding_response().then_some(()),
        );
        let next = stored();
        let new_key = set_key(&next);
        let new_port = next["port"].as_u64().unwrap();
        assert_ne!(new_key, old_key);
        assert_eq!(next["version"], original["version"]);
        assert_eq!(next["generation"], 2);
        assert_eq!(daemon.request("GET", app_url, None).1["port"], old_port);
        assert_binding(old_port, first);
        assert_binding(new_port, second);
        assert_eq!(
            bucket.get(&old_key).as_deref(),
            Some(old_ciphertext.as_str())
        );
        let new_ciphertext = bucket.get(&new_key).unwrap();
        for ciphertext in [&old_ciphertext, &new_ciphertext] {
            assert!(ciphertext.starts_with("age-encryption.org/v1\n"));
            assert!(!ciphertext.contains(first) && !ciphertext.contains(second));
        }

        // Keep the real predecessor from processing shutdown long enough to
        // observe post-ACK publication before the supervisor has reaped it.
        signal(old_pid, libc::SIGSTOP);
        proxy.forward_held_response();
        wait_until("the acknowledged Slot", Duration::from_secs(4), || {
            (daemon.request("GET", app_url, None).1["port"] == new_port).then_some(())
        });
        let still_alive = process_alive(old_pid);
        let retained = bucket.get(&old_key);
        if still_alive {
            signal(old_pid, libc::SIGCONT);
        }
        let (status, rotated) = roll.join().unwrap();
        assert!(
            still_alive,
            "the predecessor did not survive until the observation"
        );
        assert_eq!(retained.as_deref(), Some(old_ciphertext.as_str()));
        assert_eq!(status, 200, "{rotated}\n{}", daemon.logs());
        assert_eq!(rotated["version"], original["version"]);
        assert_binding(new_port, second);
        new_key
    });
    assert!(!process_alive(old_pid));
    assert_eq!(bucket.keys(prefix), [new_key.as_str()]);
    assert!(daemon.stop().success());
    let restored = boot();
    assert_ne!(restored.data_dir, daemon.data_dir);
    let app = restored.request("GET", app_url, None).1;
    assert_eq!(
        app["version"],
        original["version"],
        "{app}\n{}",
        restored.logs()
    );
    assert_eq!(set_key(&stored()), new_key);
    assert_binding(app["port"].as_u64().unwrap(), second);
}

#[test]
fn a_lost_registry_ack_with_blocked_repair_keeps_the_possible_secret_set() {
    use age::secrecy::ExposeSecret as _;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate();
    let boot = || {
        harness.daemon_with(
            &bucket,
            DaemonConfig {
                endpoint: Some(proxy.endpoint.clone()),
                secrets_identity: Some(identity.to_string().expose_secret().to_owned()),
                ..DaemonConfig::default()
            },
        )
    };
    let mut daemon = boot();
    daemon.create_app("rotation");
    let artifact = daemon.stage(json!({
        "module": { "name": "worker.js", "content": "export default { fetch(_, env) { return new Response(env.TOKEN); } };" },
        "config": { "compatibility_date": "2026-09-01" },
    }));
    let request = |text: &str| {
        let mut commit = only_worker("rotation", &artifact);
        commit["secrets"] = json!({"rotation": {"TOKEN": {"type": "secret_text", "text": text}}});
        commit
    };
    let route = "/apps/rotation/commit";
    let registry = "_organism/apps/rotation.json";
    let registry_put = format!("PUT /{}/{registry}", bucket.name);
    let prefix = "_organism/secrets/rotation";
    let (status, first) = daemon.request("POST", route, Some(request("synthetic-first")));
    assert_eq!(status, 200, "{first}");
    proxy.hold_first_response_matching(&registry_put);
    let possible = thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", route, Some(request("synthetic-second"))));
        wait_until(
            "the replacement Registry ACK",
            Duration::from_secs(12),
            || proxy.holding_response().then_some(()),
        );
        let possible = bucket.get(registry).unwrap();
        proxy.refuse_matching(Some(&registry_put));
        proxy.drop_held_response();
        let (status, error) = roll.join().unwrap();
        assert_eq!(status, 500, "{error}\n{}", daemon.logs());
        possible
    });
    assert_eq!(bucket.get(registry).as_deref(), Some(possible.as_str()));
    assert_eq!(
        bucket.keys(prefix).len(),
        2,
        "unsettled CAS must retain both sets"
    );
    let old = daemon.request("GET", "/apps/rotation", None).1;
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", old["port"]), "/"),
        (200, "synthetic-first".into())
    );

    assert!(daemon.stop().success());
    proxy.refuse_matching(None);
    let restored = boot();
    assert_ne!(restored.data_dir, daemon.data_dir);
    let app = restored.request("GET", "/apps/rotation", None).1;
    assert_eq!(
        app["version"],
        first["version"],
        "{app}\n{}",
        restored.logs()
    );
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", app["port"]), "/"),
        (200, "synthetic-second".into())
    );
    let possible: Value = serde_json::from_str(&possible).unwrap();
    let accepted_key = format!(
        "{prefix}/{}/sets/{}.age",
        possible["created"],
        possible["secretSet"].as_str().unwrap()
    );
    wait_until(
        "the now-superseded set to be reclaimed",
        Duration::from_secs(12),
        || (bucket.keys(prefix) == [accepted_key.as_str()]).then_some(()),
    );
}

#[test]
fn mixed_overlap_roll_acknowledges_settings_and_workers_together() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("old"));
    let (status, patched) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({
            "memoryMb": 128,
            "env": { "PREVIOUS": "keep until ACK" },
        })),
    );
    assert_eq!(status, 200, "{patched}");
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let port = old["port"].as_u64().unwrap() as u16;
    let pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let id = daemon.stage(greeter("new"));
    let key = "_organism/apps/shop.json";
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    proxy.refuse_first_matching(&format!("PUT /{}/{key}", bucket.name));
    let mut mixed = only_worker("shop", &id);
    for field in ["owner", "adopt", "placementWeight"] {
        mixed["settings"] = json!({ (field): null });
        let (status, error) = daemon.request("POST", "/apps/shop/commit", Some(mixed.clone()));
        assert_eq!(status, 400, "{field}: {error}");
    }
    mixed["settings"] = json!({ "memoryMb": null });
    let (status, error) = daemon.request("POST", "/apps/shop/commit", Some(mixed.clone()));
    assert_eq!(status, 500, "{error}");
    assert_eq!(proxy.refused_matches(), 1);
    let stored: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    for field in [
        "app",
        "deployed",
        "version",
        "generation",
        "port",
        "artifact",
    ] {
        assert_eq!(stored[field], record[field], "{field}");
    }
    let (_, retained) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(retained["instances"][0]["pid"], pid);
    assert_eq!(
        http_get(&format!("127.0.0.1:{port}"), "/"),
        (200, "old".into())
    );
    // The PATCH moved the App to slot B, so the candidate had slot A.
    for port in [port - 2, port - 1] {
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }
    assert_eq!(retained["memoryMb"], 128);
    assert_eq!(retained["env"], old["env"]);

    let (status, accepted) = daemon.request("POST", "/apps/shop/commit", Some(mixed));
    assert_eq!(status, 200, "{accepted}");
    let stored: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert!(stored["app"]["memoryMb"].is_null());
    assert_eq!(stored["app"]["env"], old["env"]);
    assert_eq!(
        stored["generation"],
        record["generation"].as_u64().unwrap() + 1
    );
    assert_eq!(stored["artifact"], id);
    let (_, current) = daemon.request("GET", "/apps/shop", None);
    assert!(current["memoryMb"].is_null());
    assert_eq!(current["env"], old["env"]);
    assert_eq!(current["artifact"], id);
    let current_port = current["port"].as_u64().unwrap();
    assert_eq!(
        http_get(&format!("127.0.0.1:{current_port}"), "/"),
        (200, "new".into())
    );
}

#[test]
fn mixed_roll_rechecks_budget_after_another_apps_patch() {
    let harness = Harness::start();
    let first = harness::free_blocks(2);
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            budget_memory_mb: Some(2048),
            // Away from other tests' Instances, one of which could hold the
            // candidate's slot: a 409 too, before the budget is checked again.
            port_range: Some((first, first + 7)),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("old"));
    daemon.create_app("neighbor");
    let id = daemon.stage(greeter("new"));
    let mut commit = only_worker("shop", &id);
    commit["settings"] = json!({ "memoryMb": 1536 });
    let key = "_organism/apps/shop.json";
    let before = bucket.get(key).unwrap();
    // Suspend after the initial budget check but before candidate launch. An
    // independent accepted PATCH must neither wait for the Roll nor be undone.
    proxy.hold_first_response_matching(&format!(
        "GET /{}/_organism/artifacts/{id}.json",
        bucket.name
    ));
    let (status, error) = thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", "/apps/shop/commit", Some(commit)));
        wait_until(
            "the mixed Commit's Artifact read",
            Duration::from_secs(10),
            || proxy.holding_response().then_some(()),
        );
        let (status, patched) =
            daemon.request("PATCH", "/apps/neighbor", Some(json!({ "memoryMb": 1024 })));
        proxy.forward_held_response();
        assert_eq!(status, 200, "{patched}");
        roll.join().unwrap()
    });
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("host budget"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), before);
    assert_eq!(
        daemon.request("GET", "/apps/neighbor", None).1["memoryMb"],
        1024
    );
}

#[test]
fn mixed_roll_refuses_an_automatic_ceiling_that_moved_during_the_candidate() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            budget_memory_mb: Some(2048),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("old"));
    let (status, patched) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 512 })));
    assert_eq!(status, 200, "{patched}");
    daemon.create_app("neighbor");
    let asset = stage_asset(&daemon, "hello.txt", b"hold the candidate");
    let digest = asset["sha256"].as_str().unwrap().to_owned();
    let mut artifact = greeter("new");
    artifact["config"]["assets"] = json!({});
    artifact["assets"] = json!([asset]);
    let id = daemon.stage(artifact);
    let mut commit = only_worker("shop", &id);
    // Automatic memory gives shop half the budget beside neighbor.
    commit["settings"] = json!({ "memoryMb": null });
    let key = "_organism/apps/shop.json";
    let before = bucket.get(key).unwrap();
    // Hold the candidate after its Ceiling is reserved. A third automatic App
    // shrinks shop's share before settlement.
    proxy.hold_first_response_matching(&format!(
        "GET /{}/_organism/artifacts/assets/{digest}",
        bucket.name
    ));
    let (status, error) = thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", "/apps/shop/commit", Some(commit)));
        wait_until(
            "the candidate's asset read",
            Duration::from_secs(10),
            || proxy.holding_response().then_some(()),
        );
        daemon.create_app("third");
        proxy.forward_held_response();
        roll.join().unwrap()
    });
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("memory Ceiling changed"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), before);
}

#[test]
fn mixed_roll_cannot_spend_memory_from_a_delete_that_can_still_be_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            budget_memory_mb: Some(2048),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app_with(json!({ "name": "shop", "memoryMb": 512 }));
    daemon.commit_artifact("shop", greeter("old"));
    let lease_path = "/state/stacks/neighbor/stages/test/lease";
    let (status, lease) = daemon.request("POST", lease_path, Some(json!({ "ttlSeconds": 60 })));
    assert_eq!(status, 201, "{lease}");
    let headers = [
        ("Organism-Stack-Lease", lease["token"].as_str().unwrap()),
        ("Organism-Stack", "neighbor"),
        ("Organism-Stage", "test"),
    ];
    // Created under the lease, so its stack manages the App it deletes.
    let (status, body) = daemon.request_with(
        "POST",
        "/apps",
        &headers,
        Some(json!({ "name": "neighbor", "memoryMb": 1024 })),
    );
    assert_eq!(status, 201, "{body}");
    let id = daemon.stage(greeter("new"));
    let mut commit = only_worker("shop", &id);
    commit["settings"] = json!({ "memoryMb": 1536 });
    let key = "_organism/apps/shop.json";
    let before = bucket.get(key).unwrap();
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/apps/neighbor.json",
        bucket.name
    ));
    let (status, error) = thread::scope(|scope| {
        let deleting =
            scope.spawn(|| daemon.request_with("DELETE", "/apps/neighbor", &headers, None));
        wait_until(
            "the neighbor's DELETE tombstone PUT",
            Duration::from_secs(12),
            || proxy.holding().then_some(()),
        );
        let result = daemon.request("POST", "/apps/shop/commit", Some(commit));
        let released = daemon.request_with("DELETE", lease_path, &headers, None);
        let (status, error) = deleting.join().unwrap();
        proxy.release_held();
        assert_eq!(released.0, 204, "{released:?}");
        assert_eq!(status, 409, "{error}");
        result
    });
    let (_, neighbor) = daemon.request("GET", "/apps/neighbor", None);
    assert_eq!(neighbor["deleting"], false, "{neighbor}");
    assert_eq!(neighbor["memoryMb"], 1024, "{neighbor}");
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("host budget"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), before);
    let (_, shop) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(shop["memoryMb"], 512);
    let port = shop["port"].as_u64().unwrap();
    assert_eq!(
        http_get(&format!("127.0.0.1:{port}"), "/"),
        (200, "old".into())
    );
}

#[test]
fn class_rename_stops_before_launch_restores_on_failure_and_preserves_sql() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let mut sql_counter = counter();
    sql_counter["module"]["content"] = json!(sql_counter["module"]["content"].as_str().unwrap().replace(
        "const n = ((await this.state.storage.get(\"n\")) ?? 0) + 1;\n    await this.state.storage.put(\"n\", n);",
        r#"const sql = this.state.storage.sql;
    sql.exec('CREATE TABLE IF NOT EXISTS counts (n INTEGER)');
    const n = sql.exec('SELECT count(*) AS n FROM counts').one().n + 1;
    sql.exec('INSERT INTO counts VALUES (?)', n);"#,
    ));
    let id = daemon.stage(sql_counter.clone());
    daemon.commit("shop", &id);
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let port = old["port"].as_u64().unwrap() as u16;
    let old_pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let old_addr = format!("127.0.0.1:{port}");
    let new_addr = format!("127.0.0.1:{}", port + 2);
    assert_eq!(http_get(&old_addr, "/count?name=a"), (200, "1".into()));

    sql_counter["module"]["content"] = json!(
        sql_counter["module"]["content"]
            .as_str()
            .unwrap()
            .replace("Counter", "Renamed")
    );
    sql_counter["config"]["durable_objects"]["bindings"][0]["class_name"] = json!("Renamed");
    // This operation does not re-declare storage. SQL follows the uniqueKey.
    sql_counter["config"]["migrations"] =
        json!([{"tag": "rename", "renamed_classes": [{"from": "Counter", "to": "Renamed"}]}]);
    let renamed = daemon.stage(sql_counter);
    let key = "_organism/apps/shop.json";
    let put = format!("PUT /{}/{key}", bucket.name);
    proxy.refuse_first_matching(&put);
    let (status, failed) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &renamed)),
    );
    assert_eq!(status, 500, "{failed}");
    assert_eq!(proxy.refused_matches(), 1);
    assert!(!process_alive(old_pid));
    let (_, recovered) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(recovered["version"], old["version"]);
    assert_eq!(recovered["instances"][0]["generation"], 0);
    assert_eq!(recovered["port"], port);
    let recovered_pid = recovered["instances"][0]["pid"].as_u64().unwrap() as u32;
    assert_ne!(recovered_pid, old_pid);
    assert_eq!(http_get(&old_addr, "/count?name=a"), (200, "2".into()));

    proxy.hold_first_matching(&put);
    thread::scope(|scope| {
        let roll = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/shop/commit",
                Some(only_worker("shop", &renamed)),
            )
        });
        wait_until(
            "the renamed class candidate Registry write",
            Duration::from_secs(15),
            || proxy.holding().then_some(()),
        );
        let old_exited = !process_alive(recovered_pid);
        let old_slot_free = TcpListener::bind(("127.0.0.1", port)).is_ok();
        proxy.forward_held();
        assert!(old_exited && old_slot_free);
        let (status, result) = roll.join().unwrap();
        assert_eq!(status, 200, "{result}");
    });
    assert_eq!(http_get(&new_addr, "/count?name=a"), (200, "3".into()));
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert_eq!(record["generation"], 1);
    assert_eq!(
        record["classKeys"],
        json!({"4:shop:Renamed": "cells:v1:4:shop:Counter"})
    );
    assert!(daemon.stop().success());
    let restored = harness.daemon(&bucket);
    assert_ne!(restored.data_dir, daemon.data_dir);
    // No API request comes first here, and those alone wait for the restore.
    restored.wait_restored();
    assert_eq!(http_get(&new_addr, "/count?name=a"), (200, "4".into()));
    let mut commit = only_worker("shop", &renamed);
    let member =
        |greeting| json!({"script": "other", "artifact": restored.stage(greeter(greeting))});
    commit["workers"]
        .as_array_mut()
        .unwrap()
        .push(member("before"));
    let (status, response) = restored.request("POST", "/apps/shop/commit", Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    assert_eq!(http_get(&old_addr, "/count?name=a"), (200, "5".into()));
    commit["workers"][1] = member("after");
    let (status, response) = restored.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{response}");
    assert_eq!(http_get(&new_addr, "/count?name=a"), (200, "6".into()));
    let replayed: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert_eq!(replayed["generation"], 3);
    assert_eq!(replayed["classKeys"], record["classKeys"]);
}

#[test]
fn class_transfer_keeps_data_through_lost_ack_replay_and_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let route = "/apps/shop/commit";
    let key = "_organism/apps/shop.json";
    let put = format!("PUT /{}/{key}", bucket.name);
    let current = || serde_json::from_str::<Value>(&bucket.get(key).unwrap()).unwrap();
    let counter_at = |daemon: &harness::Daemon, expected: &str| {
        let app = daemon.request("GET", "/apps/shop", None).1;
        assert_eq!(
            http_get(&format!("127.0.0.1:{}", app["port"]), "/count?name=a"),
            (200, expected.into())
        );
    };
    let mut moved = counter();
    // Resolve the counter through a remote DO binding on the same App's Primary Worker.
    let mut primary = moved.clone();
    primary["config"]
        .as_object_mut()
        .unwrap()
        .remove("migrations");
    primary["config"]["durable_objects"]["bindings"][0]["script_name"] = json!("jobs");
    primary["config"]["services"] = json!([{"binding":"OTHER", "service":"other"}]);
    primary["module"]["content"] = json!(primary["module"]["content"].as_str().unwrap().replace(
        "const name = new URL(request.url).searchParams.get(\"name\");",
        "const url = new URL(request.url); if (url.pathname === '/other') return env.OTHER.fetch(request); const name = url.searchParams.get('name');",
    ));
    let original = daemon.stage(counter());
    let empty = daemon.stage(greeter("jobs"));
    let other = daemon.stage(greeter("before"));
    let mut commit = json!({
        "defaultScript": "shop",
        "workers": [
            {"script":"shop", "artifact":original},
            {"script":"jobs", "artifact":empty},
            {"script":"other", "artifact":other},
        ],
    });
    let (status, response) = daemon.request("POST", route, Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    counter_at(&daemon, "1");
    let original_record = current();

    moved["config"]["migrations"] = json!([{"transferred_classes": [
        {"from_script":"shop", "from":"Counter", "to":"Counter"},
    ]}]);
    commit["workers"][0]["artifact"] = json!(daemon.stage(primary));
    commit["workers"][1]["artifact"] = json!(daemon.stage(moved.clone()));
    proxy.hold_first_response_matching(&put);
    thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", route, Some(commit.clone())));
        wait_until("the transfer Registry ACK", Duration::from_secs(12), || {
            proxy.holding_response().then_some(())
        });
        let pending = current();
        proxy.drop_held_response();
        let (status, response) = roll.join().unwrap();
        assert_eq!(pending["generation"], 1);
        assert_eq!(status, 409, "{response}");
    });
    let repaired = current();
    for field in [
        "deployed",
        "generation",
        "version",
        "port",
        "classKeys",
        "sqliteClassKeys",
    ] {
        assert_eq!(repaired[field], original_record[field], "{field}");
    }
    counter_at(&daemon, "2");

    let (status, response) = daemon.request("POST", route, Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    let acknowledged = current();
    assert_eq!(acknowledged["generation"], 1);
    assert_eq!(
        acknowledged["sqliteClassKeys"],
        original_record["sqliteClassKeys"]
    );
    counter_at(&daemon, "3");

    // A lost client response may result in resubmitting the published Commit.
    let (status, response) = daemon.request("POST", route, Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    counter_at(&daemon, "4");
    commit["workers"][2]["artifact"] = json!(daemon.stage(greeter("after")));
    let old_pid = daemon.request("GET", "/apps/shop", None).1["instances"][0]["pid"]
        .as_u64()
        .unwrap() as u32;
    proxy.hold_first_matching(&put);
    thread::scope(|scope| {
        let roll = scope.spawn(|| daemon.request("POST", route, Some(commit.clone())));
        wait_until(
            "the unrelated Roll Registry write",
            Duration::from_secs(12),
            || proxy.holding().then_some(()),
        );
        let overlapped = process_alive(old_pid);
        proxy.forward_held();
        let (status, response) = roll.join().unwrap();
        assert_eq!(status, 200, "{response}");
        assert!(
            overlapped,
            "a settled transfer must not stop the predecessor first"
        );
    });
    let rolled = current();
    assert_eq!(rolled["generation"], 3);
    assert_eq!(rolled["classKeys"], acknowledged["classKeys"]);
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", rolled["port"]), "/other"),
        (200, "after".into())
    );
    counter_at(&daemon, "5");

    // A rebuild can change the Artifact and migration tag but not the move.
    moved["config"]["migrations"][0]["tag"] = json!("rebuilt");
    moved["module"]["content"] = json!(format!(
        "{}\n// rebuilt",
        moved["module"]["content"].as_str().unwrap()
    ));
    let move_artifact = daemon.stage(moved.clone());
    commit["workers"][1]["artifact"] = json!(move_artifact);
    let (status, response) = daemon.request("POST", route, Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    counter_at(&daemon, "6");
    assert!(daemon.stop().success());
    let restored = harness.daemon(&bucket);
    assert_ne!(restored.data_dir, daemon.data_dir);
    counter_at(&restored, "7");
    let daemon = restored;
    let (status, response) = daemon.request("POST", route, Some(commit.clone()));
    assert_eq!(status, 200, "{response}");
    counter_at(&daemon, "8");

    // Simultaneous replay and new claims must not hide the duplicate source.
    let mut duplicate = commit.clone();
    moved["config"]["durable_objects"]["bindings"][0]["class_name"] = json!("Extra");
    moved["config"]["migrations"][0]["transferred_classes"][0]["to"] = json!("Extra");
    duplicate["workers"][2]["artifact"] = json!(daemon.stage(moved));
    let active = current();
    let (status, response) = daemon.request("POST", route, Some(duplicate));
    assert_eq!(status, 400, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("transferred more than once")
    );
    assert_eq!(current(), active);

    // Once the declaration leaves the current Commit, its staged bytes no
    // longer prove anything. The source's derived key is still held by jobs.
    let mut settled = commit.clone();
    settled["workers"][1]["artifact"] = json!(original);
    let (status, response) = daemon.request("POST", route, Some(settled.clone()));
    assert_eq!(status, 200, "{response}");
    let settled_record = current();
    let (status, response) = daemon.request("POST", route, Some(commit));
    assert_eq!(status, 400, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("not recorded in the Registry")
    );
    settled["workers"][0]["artifact"] = json!(original);
    let (status, response) = daemon.request("POST", route, Some(settled));
    assert_eq!(status, 400, "{response}");
    assert!(response["error"].as_str().unwrap().contains("held by"));
    assert_eq!(current(), settled_record);

    counter_at(&daemon, "9");
    daemon.create_app("fresh");
    let (status, response) = daemon.request(
        "POST",
        "/apps/fresh/commit",
        Some(json!({
            "defaultScript":"jobs", "workers":[{"script":"jobs", "artifact":move_artifact}],
        })),
    );
    assert_eq!(status, 400, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("not recorded in the Registry")
    );
}

#[test]
fn worker_service_rename_stops_the_old_instance_even_without_classes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let id = daemon.stage(greeter("before"));
    daemon.commit("shop", &id);
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let old_pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let before = bucket.get("_organism/apps/shop.json").unwrap();
    let id = daemon.stage(greeter("after"));
    proxy.hold_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    thread::scope(|scope| {
        let roll = scope.spawn(|| {
            daemon.request(
                "POST",
                "/apps/shop/commit",
                Some(only_worker("new-name", &id)),
            )
        });
        wait_until(
            "the renamed service candidate Registry write",
            Duration::from_secs(15),
            || proxy.holding().then_some(()),
        );
        let during = bucket.get("_organism/apps/shop.json").unwrap();
        let stopped = !process_alive(old_pid);
        proxy.forward_held();
        let (status, result) = roll.join().unwrap();
        assert_eq!(status, 200, "{result}");
        assert!(stopped);
        assert_eq!(during, before);
    });
    let (_, current) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(current["defaultScript"], "new-name");
    assert_eq!(current["instances"][0]["generation"], 1);
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", current["port"]), "/"),
        (200, "after".into())
    );
}

#[test]
fn asset_body_rolls_even_when_the_config_version_is_equal() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let deploy = |body: &[u8]| {
        let digest: String = Sha256::digest(body)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let (status, error) =
            daemon.request_bytes("PUT", &format!("/artifacts/assets/{digest}"), body);
        assert_eq!(status, 204, "{error}");
        daemon.commit_artifact(
            "shop",
            json!({
                "config": { "compatibility_date": "2026-09-01", "assets": {} },
                "assets": [{ "path": "hello.txt", "sha256": digest, "size": body.len() }],
            }),
        );
        daemon.request("GET", "/apps/shop", None).1
    };
    let old = deploy(b"old asset");
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", old["port"]), "/hello.txt"),
        (200, "old asset".into())
    );
    let new = deploy(b"new asset");
    assert_eq!(new["version"], old["version"]);
    assert_ne!(new["port"], old["port"]);
    assert_eq!(new["instances"][0]["generation"], 1);
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", new["port"]), "/hello.txt"),
        (200, "new asset".into())
    );
}

#[test]
fn restart_relocates_the_instance_without_changing_version_and_publishes_after_ack() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let public = FakePublic::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            public: Some(public.config(&["example.test"])),
            env: vec![("PATH".into(), public.path())],
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let id = daemon.stage(greeter("hello again"));
    let mut commit = only_worker("shop", &id);
    commit["workers"][0]["public"] = json!({ "hostnames": ["shop.example.test"] });
    assert_eq!(
        daemon
            .request("POST", "/apps/shop/commit", Some(commit.clone()))
            .0,
        200
    );
    let (_, before) = daemon.request("GET", "/apps/shop", None);
    let pid = before["instances"][0]["pid"].as_u64().unwrap() as u32;
    let port = before["port"].as_u64().unwrap() as u16;
    let key = "_organism/apps/shop.json";
    let address = format!("127.0.0.1:{port}");
    wait_until("the first public route", Duration::from_secs(10), || {
        (pingap_routes(&daemon.data_dir).get("shop.example.test") == Some(&address)).then_some(())
    });
    proxy.hold_first_response_matching(&format!("PUT /{}/{key}", bucket.name));
    signal(pid, libc::SIGKILL);
    // Take the released slot during the crash backoff so the retry has to move.
    let _taken = wait_until(
        "the crashed Instance's port",
        Duration::from_secs(5),
        || TcpListener::bind(("127.0.0.1", port)).ok(),
    );
    wait_until("crash backoff", Duration::from_secs(5), || {
        let node = daemon.request("GET", "/apps/shop", None).1["instances"][0].clone();
        (node["running"] == false && node["backoff"]["delayMs"] == 1000).then_some(())
    });
    assert!(!process_alive(pid));
    // After SIGKILL the pinned runtime can also have to outlive the old
    // cluster lease before the replacement can pass readiness.
    let deadline = Instant::now() + Duration::from_secs(45);
    wait_until(
        "the relocated port's Registry acknowledgement",
        Duration::from_secs(46),
        || {
            let (_, pending) = daemon.request("GET", "/apps/shop", None);
            assert_eq!(
                pending["startError"],
                Value::Null,
                "{pending}\n{}",
                daemon.logs()
            );
            assert!(Instant::now() < deadline, "{pending}\n{}", daemon.logs());
            proxy.holding_response().then_some(())
        },
    );
    let (_, pending) = daemon.request("GET", "/apps/shop", None);
    let recorded: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let stopped_routes = pingap_routes(&daemon.data_dir);
    proxy.forward_held_response();
    assert_eq!(pending["port"], port, "{pending}");
    assert_eq!(pending["instances"][0]["running"], false, "{pending}");
    assert!(stopped_routes.is_empty(), "{stopped_routes:?}");
    assert_ne!(recorded["port"], port, "{recorded}");
    assert_eq!(recorded["version"], before["version"], "{recorded}");
    assert_eq!(
        recorded["generation"], before["instances"][0]["generation"],
        "{recorded}"
    );
    let running = wait_until("the replacement Instance", Duration::from_secs(10), || {
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        (app["instances"][0]["ready"] == true).then_some(app)
    });
    assert_ne!(running["instances"][0]["pid"], pid, "{running}");
    assert_eq!(running["instances"][0]["restarts"], 1, "{running}");
    assert_eq!(running["port"], recorded["port"], "{running}");
    let address = format!("127.0.0.1:{}", running["port"]);
    assert_eq!(http_get(&address, "/"), (200, "hello again".into()));
    wait_until(
        "the replacement public route",
        Duration::from_secs(10),
        || {
            (pingap_routes(&daemon.data_dir).get("shop.example.test") == Some(&address))
                .then_some(())
        },
    );
}

#[test]
fn a_refused_version_repair_keeps_the_commit_down_until_a_retry_is_acknowledged() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let id = daemon.stage(greeter("restored"));
    daemon.commit("shop", &id);
    assert!(daemon.stop().success(), "{}", daemon.logs());
    let key = "_organism/apps/shop.json";
    let original: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let mut drift = original.clone();
    drift["version"] = json!("a".repeat(64));
    bucket.put(key, &drift.to_string());
    let put = format!("PUT /{}/{key}", bucket.name);
    proxy.refuse_first_matching(&put);
    let restored = harness.daemon_with(&bucket, config());
    let (status, down) = restored.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{down}");
    assert!(
        down["startError"].is_string(),
        "{down}\n{}",
        restored.logs()
    );
    assert!(down["instances"].as_array().unwrap().is_empty(), "{down}");
    assert_eq!(down["version"], drift["version"], "{down}");
    assert_eq!(proxy.refused_matches(), 1);
    let logs = restored.logs();
    assert!(logs.contains(drift["version"].as_str().unwrap()), "{logs}");
    assert!(
        logs.contains(original["version"].as_str().unwrap()),
        "{logs}"
    );
    let running = wait_until("Version repair retry", Duration::from_secs(15), || {
        let (_, app) = restored.request("GET", "/apps/shop", None);
        (app["instances"][0]["ready"] == true).then_some(app)
    });
    assert_eq!(running["version"], original["version"], "{running}");
    assert_eq!(running["startError"], Value::Null, "{running}");
    let repaired: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let mut expected = original;
    expected["nonce"] = repaired["nonce"].clone();
    assert_eq!(repaired, expected);
}

#[test]
fn shutdown_reaps_a_boot_restore_waiting_for_its_registry_ack() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    let id = daemon.stage(greeter("restored"));
    daemon.commit("shop", &id);
    assert!(daemon.stop().success(), "{}", daemon.logs());
    let key = "_organism/apps/shop.json";
    let mut drift: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    drift["version"] = json!("a".repeat(64));
    bucket.put(key, &drift.to_string());
    proxy.hold_first_response_matching(&format!("PUT /{}/{key}", bucket.name));
    let mut restored = harness.daemon_with(&bucket, config());
    wait_until(
        "boot restore's Registry acknowledgement",
        Duration::from_secs(20),
        || proxy.holding_response().then_some(()),
    );
    let pids = child_pids(restored.pid());
    assert_eq!(pids.len(), 1, "{pids:?}\n{}", restored.logs());
    let child = pids[0];
    signal(restored.pid(), libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_alive(child) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let reaped = !process_alive(child);
    if !reaped {
        // Clean up even on a regression where the daemon died before reaping.
        signal(child, libc::SIGKILL);
    }
    proxy.forward_held_response();
    let status = restored.wait(Duration::from_secs(10));
    assert!(
        reaped && status.success(),
        "reaped={reaped}, {status}\n{}",
        restored.logs()
    );
    assert!(
        restored.logs().contains("stopping every Instance"),
        "{}",
        restored.logs()
    );
}

#[test]
fn restore_refuses_to_invent_a_missing_committed_class_key() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let id = daemon.stage(counter());
    daemon.commit("shop", &id);
    assert!(daemon.stop().success(), "{}", daemon.logs());
    let key = "_organism/apps/shop.json";
    let mut corrupt: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    corrupt
        .as_object_mut()
        .unwrap()
        .remove("classKeys")
        .unwrap();
    let corrupt = corrupt.to_string();
    bucket.put(key, &corrupt);
    let restored = harness.daemon(&bucket);
    let (status, down) = restored.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{down}");
    assert!(
        down["startError"]
            .as_str()
            .unwrap()
            .contains("recorded class keys"),
        "{down}"
    );
    assert!(down["instances"].as_array().unwrap().is_empty(), "{down}");
    let (status, error) =
        restored.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id)));
    assert_eq!(status, 400, "{error}");
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("recorded class keys"),
        "{error}"
    );
    assert!(child_pids(restored.pid()).is_empty());
    assert_eq!(bucket.get(key).unwrap(), corrupt);
}

#[test]
fn registry_refusal_reaps_the_candidate_and_a_retry_only_publishes_after_ack() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let public = FakePublic::default();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            public: Some(public.config(&["example.test"])),
            env: vec![("PATH".into(), public.path())],
            ..DaemonConfig::default()
        },
    );
    let app = daemon.create_app("shop");
    let port = app["port"].as_u64().unwrap() as u16;
    let id = daemon.stage(greeter("ready"));
    let key = "_organism/apps/shop.json";
    let put = format!("PUT /{}/{key}", bucket.name);
    let mut commit = only_worker("shop", &id);
    commit["workers"][0]["public"] = json!({ "hostnames": ["shop.example.test"] });
    let request = || daemon.request("POST", "/apps/shop/commit", Some(commit.clone()));
    proxy.refuse_first_matching(&put);
    let (status, error) = request();
    assert_eq!(status, 500, "{error}");
    assert_eq!(proxy.refused_matches(), 1);
    let stored = bucket.get(key).unwrap();
    let record: Value = serde_json::from_str(&stored).unwrap();
    assert!(record["deployed"].is_null(), "{record}");
    assert!(record["version"].is_null(), "{record}");
    assert!(
        daemon.request("GET", "/apps/shop", None).1["instances"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for port in [port, port + 1] {
        assert!(
            TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "port {port} survived a refused Commit"
        );
    }

    proxy.hold_first_matching(&put);
    let committed = thread::scope(|scope| {
        let committing = scope.spawn(request);
        wait_until("the Registry PUT", Duration::from_secs(20), || {
            proxy.holding().then_some(())
        });
        let (_, pending) = daemon.request("GET", "/apps/shop", None);
        let durable = bucket.get(key).unwrap();
        let routes = pingap_routes(&daemon.data_dir);
        proxy.forward_held();
        assert!(pending["version"].is_null(), "{pending}");
        assert!(
            pending["instances"].as_array().unwrap().is_empty(),
            "{pending}"
        );
        assert_eq!(durable, stored);
        assert!(routes.is_empty(), "{routes:?}");
        let (status, body) = committing.join().unwrap();
        assert_eq!(status, 200, "{body}");
        body
    });
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["version"], committed["version"]);
    let pid = app["instances"][0]["pid"].as_u64().unwrap() as u32;
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", app["port"]), "/"),
        (200, "ready".into())
    );

    let address = format!("127.0.0.1:{}", app["port"]);
    wait_until("public route after Commit", Duration::from_secs(10), || {
        (pingap_routes(&daemon.data_dir).get("shop.example.test") == Some(&address)).then_some(())
    });
    // A committed App is still committed after its Instance goes down.
    signal(pid, libc::SIGKILL);
    wait_until("workerd to exit", Duration::from_secs(5), || {
        (daemon.request("GET", "/apps/shop", None).1["instances"][0]["running"] == false)
            .then_some(())
    });
    wait_until("public route withdrawal", Duration::from_secs(10), || {
        pingap_routes(&daemon.data_dir).is_empty().then_some(())
    });
    let stored = bucket.get(key).unwrap();
    let (status, error) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(only_worker("shop", &"a".repeat(64))),
    );
    assert_eq!(status, 404, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("not staged"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), stored);
}

#[test]
fn a_relocating_first_commit_cannot_take_a_block_reserved_by_a_create_in_flight() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let first = free_blocks(2);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            port_range: Some((first, first + 7)),
            ..DaemonConfig::default()
        },
    );
    let app = daemon.create_app("shop");
    let port = app["port"].as_u64().unwrap() as u16;
    // The candidate must move; the other block is in a CREATE whose PUT
    // hasn't reached SeaweedFS, so that App isn't in GET /apps yet.
    let _taken = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let id = daemon.stage(greeter("hello"));
    let key = "_organism/apps/shop.json";
    let stored = bucket.get(key).unwrap();
    proxy.hold_first_matching(&format!(
        "PUT /{}/_organism/apps/neighbor.json",
        bucket.name
    ));
    thread::scope(|scope| {
        let creating = scope.spawn(|| daemon.create_app("neighbor"));
        wait_until(
            "the neighbor's Registry PUT",
            Duration::from_secs(15),
            || proxy.holding().then_some(()),
        );
        let (finished, result) = std::sync::mpsc::channel();
        let daemon = &daemon;
        let committing = scope.spawn(move || {
            let answer =
                daemon.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id)));
            finished.send(()).unwrap();
            answer
        });
        let _ = result.recv_timeout(Duration::from_secs(5));
        proxy.forward_held();
        let neighbor = creating.join().unwrap();
        assert_ne!(neighbor["port"], app["port"]);
        let (status, body) = committing.join().unwrap();
        assert_eq!(status, 409, "{body}");
        assert!(body["error"].as_str().unwrap().contains("port"), "{body}");
    });
    assert_eq!(bucket.get(key).unwrap(), stored);
}

#[test]
fn deleting_during_first_commit_keeps_its_acknowledged_block_if_delete_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let first = free_blocks(1);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            port_range: Some((first, first + 3)),
            ..DaemonConfig::default()
        },
    );
    let lease_path = "/state/stacks/shop/stages/test/lease";
    let (status, lease) = daemon.request("POST", lease_path, Some(json!({ "ttlSeconds": 60 })));
    assert_eq!(status, 201, "{lease}");
    let headers = [
        ("Organism-Stack-Lease", lease["token"].as_str().unwrap()),
        ("Organism-Stack", "shop"),
        ("Organism-Stage", "test"),
    ];
    // Created under the lease, so its stack manages the App it deletes.
    let (status, body) =
        daemon.request_with("POST", "/apps", &headers, Some(json!({ "name": "shop" })));
    assert_eq!(status, 201, "{body}");
    let id = daemon.stage(greeter("hello"));
    let key = "_organism/apps/shop.json";
    let put = format!("PUT /{}/{key}", bucket.name);
    proxy.hold_first_response_matching(&put);
    let (new_status, new_body) = thread::scope(|scope| {
        let committing = scope
            .spawn(|| daemon.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id))));
        wait_until(
            "the first Commit's Registry acknowledgement",
            Duration::from_secs(15),
            || proxy.holding_response().then_some(()),
        );
        proxy.hold_first_matching(&put);
        let deleting = scope.spawn(|| daemon.request_with("DELETE", "/apps/shop", &headers, None));
        wait_until("DELETE to mark the App", Duration::from_secs(10), || {
            (daemon.request("GET", "/apps/shop", None).1["deleting"] == true).then_some(())
        });
        proxy.forward_held_response();
        let (status, error) = committing.join().unwrap();
        wait_until("the DELETE tombstone PUT", Duration::from_secs(15), || {
            proxy.holding().then_some(())
        });
        let (_, app) = daemon.request("GET", "/apps/shop", None);
        let slot_released = TcpListener::bind(("127.0.0.1", first)).is_ok();
        let create = daemon.request("POST", "/apps", Some(json!({ "name": "neighbor" })));
        let released = daemon.request_with("DELETE", lease_path, &headers, None);
        let (delete_status, delete_error) = deleting.join().unwrap();
        proxy.release_held();
        assert_eq!(status, 409, "{error}");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("committed Version"),
            "{error}"
        );
        assert!(
            app["deleting"] == true && app["instances"].as_array().unwrap().is_empty(),
            "{app}"
        );
        assert!(slot_released, "an unpublished child still held the slot");
        assert_eq!(released.0, 204, "{released:?}");
        assert_eq!(delete_status, 409, "{delete_error}");
        create
    });
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    assert_eq!(app["deleting"], false, "{app}");
    assert_eq!(record["artifact"], id);
    assert_eq!(record["port"], first);
    assert_eq!(app["version"], record["version"]);
    assert!(record["deployed"].is_object(), "{record}");
    assert_eq!(new_status, 409, "{new_body}");
}

#[test]
fn bucket_fence_reaps_both_the_serving_instance_and_one_waiting_for_registry_ack() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(6),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("serving");
    let id = daemon.stage(greeter("hello"));
    daemon.commit("serving", &id);
    let (_, serving) = daemon.request("GET", "/apps/serving", None);
    let serving_pid = serving["instances"][0]["pid"].as_u64().unwrap() as u32;
    let pending = daemon.create_app("pending");
    let port = pending["port"].as_u64().unwrap() as u16;
    let key = "_organism/apps/pending.json";
    let stored = bucket.get(key).unwrap();
    proxy.hold_first_matching(&format!("PUT /{}/{key}", bucket.name));

    // Keep the request connected without expecting an answer from the fenced API.
    let mut stream = UnixStream::connect(&daemon.socket).unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = only_worker("pending", &id).to_string();
    write!(stream, "POST /apps/pending/commit HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    wait_until(
        "the candidate reaching the Registry PUT",
        Duration::from_secs(20),
        || proxy.holding().then_some(()),
    );
    let mut pids = child_pids(daemon.pid());
    pids.sort_unstable();
    assert_eq!(pids.len(), 2, "expected both workerd children: {pids:?}");
    assert!(pids.contains(&serving_pid));
    assert!(pids.iter().copied().all(process_alive));
    assert!(
        daemon.request("GET", "/apps/pending", None).1["instances"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"successor","expiresAt":99999999999999}"#,
    );
    assert!(
        !daemon.wait(Duration::from_secs(12)).success(),
        "{}",
        daemon.logs()
    );
    // The lease can also run out before the renewal that would find the
    // successor.
    let logs = daemon.logs();
    assert!(
        logs.contains("lost the Bucket lease")
            || logs.contains("expired before it could be renewed"),
        "{logs}"
    );
    assert!(pids.into_iter().all(|pid| !process_alive(pid)));
    proxy.release_held();
    assert_eq!(bucket.get(key).unwrap(), stored);
    for port in [port, port + 1] {
        assert!(
            TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "fenced candidate retained port {port}"
        );
    }
}

#[test]
fn a_candidate_exit_during_registry_put_does_not_advance_the_roll() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("old"));
    let (_, old) = daemon.request("GET", "/apps/shop", None);
    let old_pid = old["instances"][0]["pid"].as_u64().unwrap() as u32;
    let key = "_organism/apps/shop.json";
    let stored: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    let id = daemon.stage(greeter("new"));
    proxy.hold_first_matching(&format!("PUT /{}/{key}", bucket.name));
    thread::scope(|scope| {
        let roll = scope
            .spawn(|| daemon.request("POST", "/apps/shop/commit", Some(only_worker("shop", &id))));
        wait_until(
            "the replacement's Registry PUT",
            Duration::from_secs(15),
            || proxy.holding().then_some(()),
        );
        let candidate = child_pids(daemon.pid())
            .into_iter()
            .find(|pid| *pid != old_pid)
            .expect("private candidate");
        signal(candidate, libc::SIGKILL);
        wait_until(
            "the replacement being reaped",
            Duration::from_secs(5),
            || (!process_alive(candidate)).then_some(()),
        );
        proxy.forward_held();
        let (status, result) = roll.join().unwrap();
        assert_eq!(status, 409, "{result}");
    });
    assert!(process_alive(old_pid));
    let recovered: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    for field in ["version", "generation", "port", "deployed"] {
        assert_eq!(recovered[field], stored[field], "{field}");
    }
    assert_eq!(
        http_get(&format!("127.0.0.1:{}", old["port"]), "/"),
        (200, "old".into())
    );
}

#[test]
fn a_create_cannot_replace_a_legacy_record_that_requires_migration() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    assert!(daemon.stop().success());
    let key = "_organism/apps/shop.json";
    let mut legacy: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    legacy["runtime"] = json!("celld");
    legacy["committing"] = json!("organism-router");
    legacy["accessCommitPending"] = json!(true);
    legacy["rollingBack"] = json!(true);
    let legacy = legacy.to_string();
    bucket.put(key, &legacy);
    let daemon = harness.daemon(&bucket);
    let (status, result) = daemon.request("POST", "/apps", Some(json!({"name": "shop"})));
    assert!(status >= 400, "{status}: {result}");
    assert_eq!(bucket.get(key).unwrap(), legacy);
}

#[test]
fn a_registry_record_without_a_runtime_marker_is_not_activated() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let id = daemon.stage(greeter("legacy"));
    daemon.create_app("legacy");
    assert!(daemon.stop().success(), "{}", daemon.logs());

    let key = "_organism/apps/legacy.json";
    let mut record: Value = serde_json::from_str(&bucket.get(key).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("runtime");
    record["version"] = json!("legacy-version");
    let stored = record.to_string();
    bucket.put(key, &stored);

    let daemon = harness.daemon(&bucket);
    let (_, app) = daemon.request("GET", "/apps/legacy", None);
    assert_eq!(app["version"], "legacy-version", "{app}");
    assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
    assert!(
        app["startError"].as_str().unwrap().contains("INFRA-459"),
        "{app}"
    );
    let (status, error) = daemon.request(
        "POST",
        "/apps/legacy/commit",
        Some(only_worker("legacy", &id)),
    );
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"].as_str().unwrap().contains("INFRA-459"),
        "{error}"
    );
    assert_eq!(bucket.get(key).unwrap(), stored);
}
