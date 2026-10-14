//! An App's live Node output, `GET /apps/{name}/logs`, exercised through TCP
//! against a real Node.

mod harness;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use harness::{Daemon, DaemonConfig, Harness, try_http_get};
use serde_json::{Value, json};

/// A Worker logging each request's path at the level its `level` query
/// parameter names.
fn logger() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  fetch(request) {
    const url = new URL(request.url);
    const level = url.searchParams.get("level") ?? "log";
    console[level](`saw ${url.pathname}`);
    return new Response("logged");
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// Mints a stored token over the Unix socket.
fn mint(daemon: &Daemon, body: Value) -> String {
    let (status, minted) = daemon.request("POST", "/api-tokens", Some(body.clone()));
    assert_eq!(status, 201, "mint {body}: {minted}");
    minted["token"].as_str().unwrap().to_string()
}

/// Asks the App's Node for `path`, which the Worker logs.
fn visit(daemon: &Daemon, path: &str) {
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let address = format!("127.0.0.1:{}", app["port"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match try_http_get(&address, "shop", path, Some(Duration::from_secs(5))) {
            Ok(response) if response.status == 200 => return,
            outcome => assert!(
                Instant::now() < deadline,
                "GET {path} never succeeded: {outcome:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Opens the App's log stream with `token` and reads past its headers.
fn follow(daemon: &Daemon, token: &str) -> BufReader<TcpStream> {
    follow_path(daemon, token, "/apps/shop/logs")
}

/// Opens the log stream at `path` with `token` and reads past its headers.
fn follow_path(daemon: &Daemon, token: &str, path: &str) -> BufReader<TcpStream> {
    let address = daemon.remote.expect("TCP API enabled");
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\r\n"
    )
    .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("200"), "{line}");
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0, "no headers");
        if line == "\r\n" {
            break;
        }
    }
    reader
}

/// The stream's next chunk, or `None` once it ends.
fn chunk(reader: &mut BufReader<TcpStream>) -> Option<Vec<u8>> {
    let mut size = String::new();
    reader.read_line(&mut size).unwrap();
    let size = usize::from_str_radix(size.trim().split(';').next().unwrap(), 16).unwrap();
    let mut chunk = vec![0; size + 2];
    reader.read_exact(&mut chunk).unwrap();
    chunk.truncate(size);
    (size > 0).then_some(chunk)
}

/// Reads the stream's lines until one whose message is `message`.
fn line_saying(reader: &mut BufReader<TcpStream>, message: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut pending = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "no line said {message:?}");
        pending.extend(chunk(reader).expect("the stream ended"));
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let value: Value = serde_json::from_slice(&pending[..end]).unwrap();
            pending.drain(..=end);
            if value["message"] == message {
                return value;
            }
        }
    }
}

#[test]
fn logs_stream_the_backlog_then_follow_to_whoever_may_read_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    daemon.commit_artifact("shop", logger());
    let observer = mint(&daemon, json!({ "name": "console", "role": "observer" }));
    let outsider = mint(
        &daemon,
        json!({
            "name": "blog-ci",
            "role": "deploy",
            "scope": { "stack": "blog", "stages": ["prod"], "allow": [] },
        }),
    );

    assert_eq!(
        daemon
            .remote_request("GET", "/apps/shop/logs", None, None)
            .0,
        401
    );
    // The App is managed by no stack, so no deploy token's Scope reaches it.
    let (status, body) = daemon.remote_request("GET", "/apps/shop/logs", Some(&outsider), None);
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        daemon
            .remote_request("GET", "/apps/nowhere/logs", Some(&observer), None)
            .0,
        404
    );

    // Printed before anyone follows: the backlog.
    visit(&daemon, "/before?level=error");
    let mut stream = follow(&daemon, &observer);
    let before = line_saying(&mut stream, "saw /before");
    assert_eq!(before["level"], "error", "{before}");
    assert_eq!(before["node"], "shop.0", "{before}");
    assert_eq!(before["stream"], "stdout", "{before}");
    assert_eq!(before["worker"], Value::Null, "{before}");
    assert!(before["ts"].as_u64().is_some(), "{before}");

    // Printed while following: a live line.
    visit(&daemon, "/after?level=warn");
    let after = line_saying(&mut stream, "saw /after");
    assert_eq!(after["level"], "warn", "{after}");

    // Deleting the App ends the stream.
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");
    // The Node's last words may come first.
    while chunk(&mut stream).is_some() {}
}

/// A Worker that, per request, fetches its `TARGET` var's URL presenting
/// `CANARY` as a bearer token, then logs `fetched`.
fn bearer() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    const response = await fetch(env.TARGET, { headers: { authorization: `Bearer ${env.CANARY}` } });
    await response.text();
    console.log("fetched");
    return new Response("fetched");
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01", "vars": { "TARGET": "", "CANARY": "" } },
    })
}

/// Answers every connection on a free loopback port with an empty 200,
/// and returns the port.
fn answer_everything() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    port
}

#[test]
fn logs_leave_out_what_celld_traces_below_info() {
    const CANARY: &str = "canary-bearer-7f3a91";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    // A deployer can raise celld's dependencies to TRACE, where an HTTP
    // client may print the headers of a Worker's outgoing request.
    daemon.create_app_with(json!({ "name": "shop", "env": { "RUST_LOG": "trace" } }));
    let mut worker = bearer();
    worker["config"]["vars"] = json!({
        "TARGET": format!("http://127.0.0.1:{}/", answer_everything()),
        "CANARY": CANARY,
    });
    daemon.commit_artifact("shop", worker);
    let observer = mint(&daemon, json!({ "name": "console", "role": "observer" }));
    visit(&daemon, "/");
    daemon.wait_for_log("fetched", Duration::from_secs(20));

    let mut stream = follow(&daemon, &observer);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut streamed = Vec::new();
    while !String::from_utf8_lossy(&streamed).contains(r#""message":"fetched""#) {
        assert!(Instant::now() < deadline, "no line said fetched");
        streamed.extend(chunk(&mut stream).expect("the stream ended"));
    }
    let streamed = String::from_utf8_lossy(&streamed);
    assert!(
        !streamed.contains(CANARY),
        "the App's logs carry the canary"
    );
    assert!(
        !streamed.contains(r#""level":"debug""#),
        "a DEBUG line was kept"
    );
    assert!(
        !streamed.contains("hyper"),
        "an HTTP client's line was kept"
    );
    // The journal still has them.
    assert!(
        daemon.logs().contains(" TRACE hyper"),
        "celld traced no HTTP"
    );
}

/// The member `shop-api`, which tags what it logs as its Entry wrapper
/// would (ADR 0018).
fn api_member() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  fetch() {
    console.log("[organism:shop-api] api handled");
    return new Response("api");
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// The anchor `shop`, which logs tagged, calls `shop-api`, then prints a
/// tag naming no Worker of the App.
fn tagging_anchor() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request, env) {
    console.error("[organism:shop] anchor saw " + new URL(request.url).pathname);
    await (await env.API.fetch(request)).text();
    console.warn("[organism:blog] spoofed");
    return new Response("done");
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "services": [{ "binding": "API", "service": "shop-api" }],
        },
    })
}

/// Every line the stream at `path` holds up to the `spoofed` line, the
/// last the anchor prints, which every view shows.
fn lines_until_spoofed(daemon: &Daemon, token: &str, path: &str) -> Vec<Value> {
    let mut stream = follow_path(daemon, token, path);
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut pending, mut lines) = (Vec::new(), Vec::new());
    loop {
        assert!(
            Instant::now() < deadline,
            "{path} never showed the spoofed line"
        );
        pending.extend(chunk(&mut stream).expect("the stream ended"));
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let value: Value = serde_json::from_slice(&pending[..end]).unwrap();
            pending.drain(..=end);
            let last = value["message"] == "[organism:blog] spoofed";
            lines.push(value);
            if last {
                return lines;
            }
        }
    }
}

/// The `(worker, message)` of each line a Worker printed, and whether
/// any of them are Node lines.
fn by_worker(lines: &[Value]) -> (Vec<(String, String)>, bool) {
    let workers = lines
        .iter()
        .filter_map(|line| {
            Some((
                line["worker"].as_str()?.to_owned(),
                line["message"].as_str()?.to_owned(),
            ))
        })
        .collect();
    (workers, lines.iter().any(|line| line["worker"].is_null()))
}

#[test]
fn a_workers_logs_hold_its_own_lines_and_the_nodes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    let api = daemon.stage(api_member());
    let anchor = daemon.stage(tagging_anchor());
    let (status, body) = daemon.request(
        "POST",
        "/apps/shop/commit",
        Some(json!({
            "workers": [
                { "artifact": api, "script": "shop-api", "service": null, "public": null },
                { "artifact": anchor, "script": "shop", "service": null, "public": null },
            ],
            "defaultScript": "shop",
        })),
    );
    assert_eq!(status, 200, "commit: {body}");
    let observer = mint(&daemon, json!({ "name": "console", "role": "observer" }));
    visit(&daemon, "/");

    let anchor_line = ("shop".to_owned(), "anchor saw /".to_owned());
    let api_line = ("shop-api".to_owned(), "api handled".to_owned());
    let all = lines_until_spoofed(&daemon, &observer, "/apps/shop/logs");
    assert_eq!(
        by_worker(&all),
        (vec![anchor_line.clone(), api_line.clone()], true)
    );
    let anchor_view = lines_until_spoofed(&daemon, &observer, "/apps/shop/logs?worker=shop");
    assert_eq!(by_worker(&anchor_view), (vec![anchor_line], true));
    let api_view = lines_until_spoofed(&daemon, &observer, "/apps/shop/logs?worker=shop-api");
    assert_eq!(by_worker(&api_view), (vec![api_line], true));

    // celld's level prefix comes before the tag; a tag naming no Worker of
    // the App leaves a Node line with its text intact.
    let saw = all
        .iter()
        .find(|line| line["message"] == "anchor saw /")
        .unwrap();
    assert_eq!(saw["level"], "error", "{saw}");
    let spoofed = all.last().unwrap();
    assert_eq!(
        (spoofed["level"].as_str(), spoofed["worker"].is_null()),
        (Some("warn"), true)
    );

    // organismd's word on a Node's exit is a Node line every view shows.
    let mut api_stream = follow_path(&daemon, &observer, "/apps/shop/logs?worker=shop-api");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    harness::signal(
        app["nodes"][0]["pid"].as_u64().unwrap() as u32,
        libc::SIGKILL,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut pending = Vec::new();
    let exited = loop {
        assert!(Instant::now() < deadline, "no line said the Node exited");
        pending.extend(chunk(&mut api_stream).expect("the stream ended"));
        let text = String::from_utf8_lossy(&pending).into_owned();
        let found = (text.lines())
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| {
                (line["message"].as_str()).is_some_and(|m| m.starts_with("organism: node exited"))
            });
        if let Some(line) = found {
            break line;
        }
    };
    assert_eq!(
        (exited["level"].as_str(), exited["worker"].is_null()),
        (Some("error"), true),
        "{exited}"
    );
}
