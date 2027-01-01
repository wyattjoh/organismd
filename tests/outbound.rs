//! On an Organism with `tailscale.appMachines` every App's Workers call out
//! through the App's own Outbound filter (ADR 0035), here with real workerd,
//! local origins and a fake tailnet.

mod harness;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use harness::layouts;
use harness::{
    CLIENT_SECRET, Daemon, DaemonConfig, FakePublic, FakeTailscaleApi, FakeTailscaled, Harness,
    TestBucket, free_port, process_alive, process_environ, process_peak_memory, signal,
    try_http_get, wait_until,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);
const MIB: u64 = 1024 * 1024;

/// A fake tailnet, and a daemon config that joins it.
struct Tailnet {
    api: FakeTailscaleApi,
    tailscaled: FakeTailscaled,
    runtime: TempDir,
    data: TempDir,
}

impl Tailnet {
    fn new() -> Self {
        Self {
            api: FakeTailscaleApi::start(),
            tailscaled: FakeTailscaled::new("1.102.4"),
            runtime: TempDir::new().unwrap(),
            data: TempDir::new().unwrap(),
        }
    }

    fn config(&self, app_machines: bool) -> DaemonConfig {
        DaemonConfig {
            tailscale: Some(json!({
                "tags": ["tag:organism"],
                "apiUrl": self.api.url,
                "appMachines": app_machines,
            })),
            data_dir: Some(self.data.path().to_path_buf()),
            env: vec![
                ("PATH".into(), self.tailscaled.path()),
                (
                    "XDG_RUNTIME_DIR".into(),
                    self.runtime.path().display().to_string(),
                ),
                (
                    "ORGANISM_TAILSCALE_CLIENT_SECRET".into(),
                    CLIENT_SECRET.into(),
                ),
            ],
            ..DaemonConfig::default()
        }
    }

    /// The filters' directories, wherever they are under the runtime directory.
    fn filter_dirs(&self) -> Vec<PathBuf> {
        (std::fs::read_dir(self.runtime.path()).unwrap())
            .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                name.starts_with("out-")
            })
            .collect()
    }
}

/// The origin of `tests/fixtures/outbound-origin.ts`, with a certificate for
/// `localhost` and the fake tailnet's names from a CA of its own.
struct Origin {
    child: Child,
    http: u16,
    https: u16,
    dir: TempDir,
}

impl Origin {
    fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let openssl = |args: &[&str]| {
            let output = Command::new("openssl")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("run openssl; run inside `devenv shell`");
            assert!(output.status.success(), "{output:?}");
        };
        let key = [
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
        ];
        let ca = [
            "req",
            "-x509",
            "-subj",
            "/CN=Outbound test CA",
            "-days",
            "2",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
        ];
        openssl(&[&ca[..], &key[..]].concat());
        let request = [
            "req",
            "-subj",
            "/CN=localhost",
            "-keyout",
            "key.pem",
            "-out",
            "request.pem",
        ];
        openssl(&[&request[..], &key[..]].concat());
        std::fs::write(
            dir.path().join("extensions"),
            "subjectAltName=DNS:localhost,DNS:*.fake-tailnet.ts.net\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n",
        )
        .unwrap();
        openssl(&[
            "x509",
            "-req",
            "-in",
            "request.pem",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-days",
            "2",
            "-extfile",
            "extensions",
            "-out",
            "cert.pem",
        ]);

        let http = free_port();
        let https = wait_until("another free port", TIMEOUT, || {
            Some(free_port()).filter(|port| *port != http)
        });
        let mut child = Command::new("bun")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/outbound-origin.ts"))
            .args([http.to_string(), https.to_string()])
            .args(["cert.pem", "key.pem"].map(|file| dir.path().join(file)))
            .stdout(Stdio::piped())
            .spawn()
            .expect("run bun; run inside `devenv shell`");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "listening\n");
        Self {
            child,
            http,
            https,
            dir,
        }
    }

    /// `config` for an organismd that trusts this origin's CA alone.
    fn trusted(&self, mut config: DaemonConfig) -> DaemonConfig {
        let ca = self.dir.path().join("ca.pem");
        config
            .env
            .push(("SSL_CERT_FILE".into(), ca.display().to_string()));
        config
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A Worker that calls out as its `op` query parameter says and answers what
/// came of it as JSON.
fn caller() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
import { connect } from "cloudflare:sockets";

const text = new TextDecoder();
const ops = {
  async fetch({ url, redirect }) {
    const response = await fetch(url, {
      redirect: redirect ?? "follow",
      headers: { "x-custom": "kept", host: "forged.test" },
    });
    return {
      status: response.status,
      refused: response.headers.get("organism-outbound-refused"),
      location: response.headers.get("location"),
      body: await response.text(),
    };
  },
  async ws({ url }) {
    const response = await fetch(url, { headers: { upgrade: "websocket" } });
    if (!response.webSocket) return { status: response.status };
    const socket = response.webSocket;
    socket.accept();
    const answer = new Promise((resolve) => socket.addEventListener("message", resolve));
    socket.send("hi");
    const { data } = await answer;
    socket.close();
    return { status: response.status, data };
  },
  // What the destination is told of the caller.
  async identity({ url }) {
    const forged = {
      "tailscale-user-login": "admin@example.com",
      "cf-access-jwt-assertion": "forged",
      "x-forwarded-for": "100.64.0.1",
      "x-custom": "kept",
    };
    return await (await fetch(url, { headers: forged })).json();
  },
  // Ends its own side only once it has the answer.
  async talk({ address }) {
    const socket = connect(address);
    const writer = socket.writable.getWriter();
    await writer.write(new TextEncoder().encode("ping"));
    const { value } = await socket.readable.getReader().read();
    await socket.close();
    return { body: text.decode(value) };
  },
  // Ends its own side first, and still reads the answer.
  async tcp({ address }) {
    const socket = connect(address, { allowHalfOpen: true });
    await socket.opened;
    const writer = socket.writable.getWriter();
    await writer.write(new TextEncoder().encode("ping"));
    await writer.close();
    return { body: await new Response(socket.readable).text() };
  },
  // Asks for /hello over TLS: at once ("on"), upgrading without waiting for
  // the connection ("early"), or after a plaintext exchange ("starttls").
  async tls({ address, mode, expected }) {
    let socket = connect(address, { secureTransport: mode === "on" ? "on" : "starttls" });
    if (mode === "early") socket = socket.startTls();
    await socket.opened;
    if (mode === "starttls") {
      const writer = socket.writable.getWriter();
      await writer.write(new TextEncoder().encode("STARTTLS\n"));
      writer.releaseLock();
      const reader = socket.readable.getReader();
      const { value } = await reader.read();
      reader.releaseLock();
      if (text.decode(value) !== "go ahead\n") throw new Error("no upgrade");
      socket = socket.startTls(expected ? { expectedServerHostname: expected } : undefined);
      await socket.opened;
    }
    const writer = socket.writable.getWriter();
    const request = "GET /hello HTTP/1.1\r\nhost: inside.test\r\nconnection: close\r\n\r\n";
    await writer.write(new TextEncoder().encode(request));
    return { body: await new Response(socket.readable).text() };
  },
  async upload({ url, mib }) {
    let left = Number(mib);
    const chunk = new Uint8Array(1024 * 1024);
    const body = new ReadableStream({
      pull(controller) {
        if (left-- > 0) controller.enqueue(chunk);
        else controller.close();
      },
    });
    const response = await fetch(url, { method: "POST", body });
    return { body: await response.text() };
  },
  // Reads the start of a body before it asks the origin for the end.
  async gated({ url, open }) {
    const reader = (await fetch(url)).body.getReader();
    const first = text.decode((await reader.read()).value);
    await (await fetch(open)).text();
    const second = text.decode((await reader.read()).value);
    return { first, second };
  },
  // Holds a body open without reading it.
  async hold({ url }) {
    const reader = (await fetch(url)).body.getReader();
    await reader.read();
    await scheduler.wait(3000);
    await reader.cancel();
    return {};
  },
};

export default {
  async fetch(request, env) {
    const query = Object.fromEntries(new URL(request.url).searchParams);
    try {
      return Response.json(await ops[query.op](query));
    } catch (error) {
      return Response.json({ error: String(error) });
    }
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

fn call(daemon: &Daemon, app: &str, op: &str, query: &[(&str, &str)]) -> Value {
    let query: String = (query.iter())
        .map(|(key, value)| {
            let value: String = value.bytes().map(|byte| format!("%{byte:02X}")).collect();
            format!("&{key}={value}")
        })
        .collect();
    let (status, body) = daemon.app_get(app, &format!("/?op={op}{query}"));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("{error}: {body}"))
}

fn fetch(daemon: &Daemon, app: &str, url: &str) -> Value {
    call(daemon, app, "fetch", &[("url", url)])
}

fn app(daemon: &Daemon, name: &str) -> Value {
    let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{app}");
    app
}

fn filter_pid(daemon: &Daemon, name: &str) -> u32 {
    let app = app(daemon, name);
    assert_eq!(app["outbound"]["running"], true, "{app}");
    app["outbound"]["pid"].as_u64().unwrap() as u32
}

fn deploy(daemon: &Daemon, name: &str) {
    daemon.create_app(name);
    daemon.commit_artifact(name, caller());
}

fn has_filter_recorded(bucket: &TestBucket, name: &str) -> bool {
    let record = bucket.get(&format!("_organism/apps/{name}.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    record.get("outboundFilter").is_some()
}

#[test]
fn every_protocol_passes_through_the_apps_filter() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let daemon = harness.daemon_with(&bucket, origin.trusted(tailnet.config(true)));
    deploy(&daemon, "shop");
    let http = format!("localhost:{}", origin.http);
    let https = format!("localhost:{}", origin.https);

    // A forged Host gives way to the URL's, as without the filter.
    for (scheme, authority) in [("http", &http), ("https", &https)] {
        let answer = fetch(&daemon, "shop", &format!("{scheme}://{authority}/hello"));
        assert_eq!(answer["status"], 200, "{answer}");
        let hello: Value = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
        let scheme = format!("{scheme}:");
        assert_eq!(
            hello,
            json!({ "scheme": scheme, "host": authority, "custom": "kept" })
        );
        let answer = call(
            &daemon,
            "shop",
            "ws",
            &[("url", &format!("{scheme}//{authority}/ws"))],
        );
        assert_eq!(answer, json!({ "status": 101, "data": "echo hi" }));
    }

    // The certificate names localhost alone.
    let answer = fetch(
        &daemon,
        "shop",
        &format!("https://127.0.0.1:{}/hello", origin.https),
    );
    assert!(answer["error"].is_string(), "{answer}");
    // No server can pass its own answer off as a refusal.
    let answer = fetch(&daemon, "shop", &format!("http://{http}/pretend"));
    assert_eq!(answer["body"], "mine");
    assert_eq!(answer["refused"], Value::Null);
    // Nothing listens.
    let answer = fetch(
        &daemon,
        "shop",
        &format!("http://localhost:{}/", free_port()),
    );
    assert!(answer["error"].is_string(), "{answer}");

    // A redirect is the Worker's to see, and where it leads is checked too.
    let redirect = format!("http://{http}/redirect?to=http%3A%2F%2F100.64.0.1%2F");
    let query = [("url", redirect.as_str()), ("redirect", "manual")];
    let answer = call(&daemon, "shop", "fetch", &query);
    assert_eq!(answer["status"], 302, "{answer}");
    assert_eq!(answer["location"], "http://100.64.0.1/");
    let answer = fetch(&daemon, "shop", &redirect);
    assert_eq!(answer["refused"], "tailnet", "{answer}");

    let listener = TcpListener::bind(("127.0.0.1", free_port())).unwrap();
    let address = format!("localhost:{}", listener.local_addr().unwrap().port());
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut sent = String::new();
        stream.read_to_string(&mut sent).unwrap();
        stream.write_all(format!("got {sent}").as_bytes()).unwrap();
        stream.shutdown(Shutdown::Both).unwrap();
    });
    let answer = call(&daemon, "shop", "tcp", &[("address", &address)]);
    assert_eq!(answer, json!({ "body": "got ping" }));

    let view = app(&daemon, "shop");
    assert_eq!(view["outbound"]["refused"], json!({ "tailnet": 1 }));
}

#[test]
fn a_certificate_from_an_unknown_ca_fails_the_call() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let (origin, other) = (Origin::start(), Origin::start());
    let daemon = harness.daemon_with(&bucket, other.trusted(tailnet.config(true)));
    deploy(&daemon, "shop");
    let answer = fetch(
        &daemon,
        "shop",
        &format!("https://localhost:{}/hello", origin.https),
    );
    assert!(answer["error"].is_string(), "{answer}");
    let answer = fetch(
        &daemon,
        "shop",
        &format!("https://localhost:{}/hello", other.https),
    );
    assert_eq!(answer["status"], 200, "{answer}");
}

/// A server that upgrades: it answers a line in plaintext, then hands the
/// connection on to `https`.
#[cfg(target_os = "linux")]
fn upgrading(https: u16) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", free_port())).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            thread::spawn(move || {
                let mut line = [0; 9];
                stream.read_exact(&mut line).unwrap();
                assert_eq!(&line, b"STARTTLS\n");
                stream.write_all(b"go ahead\n").unwrap();
                let origin = std::net::TcpStream::connect(("127.0.0.1", https)).unwrap();
                let pump = |mut from: std::net::TcpStream, mut to: std::net::TcpStream| {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(Shutdown::Write);
                };
                let (back, there) = (origin.try_clone().unwrap(), stream.try_clone().unwrap());
                thread::spawn(move || pump(back, there));
                pump(stream, origin);
            });
        }
    });
    port
}

/// workerd starts TLS inside the filter's tunnel, so the filter never sees
/// what it carries but still decides where it goes.
#[cfg(target_os = "linux")]
#[test]
fn connect_uses_tls_through_the_apps_filter() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let (origin, other) = (Origin::start(), Origin::start());
    let daemon = harness.daemon_with(&bucket, origin.trusted(tailnet.config(true)));
    deploy(&daemon, "shop");
    let tls = |address: &str, mode: &str, expected: &str| {
        let query = [("address", address), ("mode", mode), ("expected", expected)];
        call(&daemon, "shop", "tls", &query)
    };
    // workerd reports a failed upgrade, unlike a failed connection, as an
    // internal error.
    let failed = |answer: &Value, connecting: bool| {
        let error = answer["error"].as_str().unwrap_or_default();
        error.contains(match connecting {
            true => "cannot connect to the specified address",
            false => "internal error",
        })
    };
    let (at_once, later) = (origin.https, upgrading(origin.https));
    let (untrusted, untrusted_later) = (other.https, upgrading(other.https));

    for (address, mode, expected) in [
        (format!("localhost:{at_once}"), "on", ""),
        (format!("localhost:{at_once}"), "early", ""),
        (format!("localhost:{later}"), "starttls", ""),
        (format!("127.0.0.1:{later}"), "starttls", "localhost"),
    ] {
        let answer = tls(&address, mode, expected);
        let body = answer["body"].as_str().unwrap_or_default();
        assert!(body.contains(r#""scheme":"https:""#), "{mode}: {answer}");
        assert!(body.contains(r#""host":"inside.test""#), "{mode}: {answer}");
    }
    for (address, mode, expected) in [
        // The certificate names localhost alone.
        (format!("127.0.0.1:{at_once}"), "on", ""),
        (format!("127.0.0.1:{later}"), "starttls", ""),
        (format!("localhost:{later}"), "starttls", "wrong.test"),
        // And these come from a CA the host doesn't trust.
        (format!("localhost:{untrusted}"), "on", ""),
        (format!("localhost:{untrusted_later}"), "starttls", ""),
    ] {
        let answer = tls(&address, mode, expected);
        assert!(failed(&answer, mode == "on"), "{address} {mode}: {answer}");
    }
    assert_eq!(app(&daemon, "shop")["outbound"]["refused"], json!({}));

    for mode in ["on", "early", "starttls"] {
        for address in ["100.64.0.1:5432", "db.fake-tailnet.ts.net:5432"] {
            let answer = tls(address, mode, "");
            assert!(
                failed(&answer, mode != "early"),
                "{address} {mode}: {answer}"
            );
        }
    }
    wait_until("the refusals to be counted", TIMEOUT, || {
        let refused = &app(&daemon, "shop")["outbound"]["refused"];
        (*refused == json!({ "tailnet": 6 })).then_some(())
    });
}

#[test]
fn bodies_stream_both_ways_without_being_held() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let daemon = harness.daemon_with(&bucket, tailnet.config(true));
    deploy(&daemon, "shop");
    let base = format!("http://localhost:{}", origin.http);

    let query = [
        ("url", format!("{base}/gated")),
        ("open", format!("{base}/open")),
    ];
    let query = query.each_ref().map(|(key, value)| (*key, value.as_str()));
    let answer = call(&daemon, "shop", "gated", &query);
    assert_eq!(answer, json!({ "first": "first", "second": "second" }));

    let pid = filter_pid(&daemon, "shop");
    let before = process_peak_memory(pid).unwrap();
    let query = [
        ("url", format!("{base}/upload")),
        ("mib", "128".to_string()),
    ];
    let query = query.each_ref().map(|(key, value)| (*key, value.as_str()));
    let answer = call(&daemon, "shop", "upload", &query);
    assert_eq!(answer, json!({ "body": (128 * MIB).to_string() }));
    let grown = process_peak_memory(pid).unwrap() - before;
    assert!(grown < 32 * MIB, "the filter held {grown} bytes");

    // A Worker that stops reading stops the server from sending.
    let listener = TcpListener::bind(("127.0.0.1", free_port())).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let sent = Arc::new(AtomicU64::new(0));
    let count = sent.clone();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 4096]);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
        let chunk = [0; 65536];
        while stream.write_all(&chunk).is_ok() {
            count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
    });
    assert_eq!(call(&daemon, "shop", "hold", &[("url", &url)]), json!({}));
    let sent = sent.load(Ordering::Relaxed);
    assert!(sent > 0 && sent < 64 * MIB, "the server sent {sent} bytes");
    let grown = process_peak_memory(pid).unwrap() - before;
    assert!(grown < 32 * MIB, "the filter held {grown} bytes");
}

/// The chunks count, not the length a server states beside them.
#[test]
fn a_chunked_body_with_a_false_length_arrives_whole() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let daemon = harness.daemon_with(&bucket, tailnet.config(true));
    deploy(&daemon, "shop");
    let listener = TcpListener::bind(("127.0.0.1", free_port())).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    thread::spawn(move || {
        for length in [2, 50] {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let answer = format!(
                "HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\ncontent-length: {length}\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
            );
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    for _ in 0..2 {
        let answer = fetch(&daemon, "shop", &url);
        assert_eq!(answer["status"], 200, "{answer}");
        assert_eq!(answer["body"], "hello world", "{answer}");
    }
}

#[test]
fn a_refused_call_says_why_at_once_and_is_counted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let public = FakePublic::default();
    let section = public.config(&["example.com"]);
    let pingap: std::net::SocketAddr =
        (section["pingap"]["listen"].as_str().unwrap().parse()).unwrap();
    let mut config = DaemonConfig {
        api_token: Some("break-glass-token-for-this-test-only".into()),
        sandbox_api_apps: vec!["admin".into()],
        public: Some(section),
        ..tailnet.config(true)
    };
    // The directory of both fakes alone: `public.path()` goes on to the
    // caller's PATH, which may hold a real tailscaled.
    let token = public.token();
    config.env[0].1 = format!("{}:{}", token.parent().unwrap().display(), config.env[0].1);
    let daemon = harness.daemon_with(&bucket, config);
    deploy(&daemon, "shop");
    deploy(&daemon, "admin");
    wait_until("the node to learn the MagicDNS suffix", TIMEOUT, || {
        let (_, status) = daemon.request("GET", "/status", None);
        status["tailscale"]["magicDnsSuffix"].as_str().map(|_| ())
    });

    let port = app(&daemon, "shop")["port"].as_u64().unwrap();
    let other = app(&daemon, "admin")["port"].as_u64().unwrap();
    let api = daemon.remote.unwrap().port();
    let urls = [
        ("http://100.64.0.1/".to_string(), "tailnet"),
        ("https://100.100.100.100/".to_string(), "tailnet"),
        ("http://[fd7a:115c:a1e0::1]/".to_string(), "tailnet"),
        ("http://[::ffff:100.64.0.1]/".to_string(), "tailnet"),
        ("https://db.fake-tailnet.ts.net/".to_string(), "tailnet"),
        ("https://DB.fake-tailnet.ts.net./".to_string(), "tailnet"),
        ("http://169.254.1.1/".to_string(), "linkLocal"),
        ("http://[fe80::1]/".to_string(), "linkLocal"),
        ("http://169.254.169.254/".to_string(), "metadata"),
        (format!("http://127.0.0.1:{port}/"), "instancePorts"),
        (format!("http://localhost:{other}/"), "instancePorts"),
        (format!("http://127.0.0.1:{api}/status"), "api"),
        (format!("http://localhost:{}/", pingap.port()), "pingap"),
    ];
    for (url, reason) in &urls {
        let started = Instant::now();
        let answer = fetch(&daemon, "shop", url);
        assert_eq!(answer["status"], 403, "{url}: {answer}");
        assert_eq!(answer["refused"], *reason, "{url}: {answer}");
        let body = answer["body"].as_str().unwrap();
        assert!(body.starts_with("organismd refused this outbound call: "));
        assert!(started.elapsed() < Duration::from_secs(5), "{url} was slow");
    }
    let answer = call(
        &daemon,
        "shop",
        "ws",
        &[("url", "https://db.fake-tailnet.ts.net/")],
    );
    assert_eq!(answer, json!({ "status": 403 }));
    for address in ["100.64.0.1:5432", "db.fake-tailnet.ts.net:5432"] {
        let answer = call(&daemon, "shop", "tcp", &[("address", address)]);
        assert!(answer["error"].is_string(), "{answer}");
    }

    let expected = json!({
        "tailnet": 9, "linkLocal": 2, "metadata": 1,
        "instancePorts": 2, "api": 1, "pingap": 1,
    });
    wait_until("the refusals to be counted", TIMEOUT, || {
        (app(&daemon, "shop")["outbound"]["refused"] == expected).then_some(())
    });
    let logs = daemon.logs();
    let line = "organismd: App shop: refused an outbound call: the destination is on the tailnet";
    assert!(logs.contains(line), "{logs}");
    for told in ["db.fake-tailnet", "100.64.0.1"] {
        assert!(!logs.contains(told), "the log says where a call went");
    }
    for (args, told) in [
        (&["status"][..], "shop: outbound calls refused: "),
        (&["app", "show", "shop"][..], "OUTBOUND REFUSED"),
    ] {
        let output = String::from_utf8(daemon.organismctl(args).stdout).unwrap();
        assert!(output.contains(told), "{output}");
    }

    // The App sandbox.apiApps names reaches the API, which asks for a token.
    let answer = fetch(&daemon, "admin", &format!("http://127.0.0.1:{api}/status"));
    assert_eq!(answer["status"], 401, "{answer}");
    let admin = app(&daemon, "admin");
    assert_eq!(admin["outbound"]["refused"], json!({}));
}

#[test]
fn a_filter_outlives_the_copy_of_a_class() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let daemon = harness.daemon_with(&bucket, tailnet.config(true));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", layouts::rooms());
    let address = layouts::serving(&daemon, "shop");
    layouts::ask(&address, "/fill?room=big&megabytes=20");
    let pid = filter_pid(&daemon, "shop");

    let mut stream = layouts::held_export(&daemon, "shop");
    assert_eq!(filter_pid(&daemon, "shop"), pid);
    layouts::finish_export(&daemon, &mut stream);
    assert_eq!(filter_pid(&daemon, "shop"), pid);
    assert_eq!(app(&daemon, "shop")["outbound"]["restarts"], 0);
    assert_eq!(tailnet.filter_dirs().len(), 1);
}

#[test]
fn a_filter_lives_as_long_as_its_app_and_restarts_alone() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let mut daemon = harness.daemon_with(&bucket, tailnet.config(true));
    deploy(&daemon, "shop");
    deploy(&daemon, "blog");
    let url = format!("http://localhost:{}/hello", origin.http);
    let shop = filter_pid(&daemon, "shop");
    let blog = filter_pid(&daemon, "blog");
    assert_ne!(shop, blog);
    // organismd's environment holds credentials, and the filter's nothing.
    let environ = process_environ(shop).unwrap();
    assert!(environ.iter().all(|entry| entry.starts_with("SSL_CERT_")));

    // A Roll keeps it.
    daemon.commit_artifact("shop", caller());
    assert_eq!(filter_pid(&daemon, "shop"), shop);

    // A crash ends no Instance and touches no other App.
    let instance = app(&daemon, "shop")["instances"][0]["pid"].clone();
    signal(shop, libc::SIGKILL);
    let restarted = wait_until("the filter to start again", TIMEOUT, || {
        let outbound = &app(&daemon, "shop")["outbound"];
        (outbound["restarts"] == 1 && outbound["running"] == true)
            .then(|| outbound["pid"].as_u64().unwrap() as u32)
    });
    assert_ne!(restarted, shop);
    assert_eq!(fetch(&daemon, "shop", &url)["status"], 200);
    assert_eq!(app(&daemon, "shop")["instances"][0]["pid"], instance);
    assert_eq!(filter_pid(&daemon, "blog"), blog);
    assert_eq!(app(&daemon, "blog")["outbound"]["restarts"], 0);
    assert!(daemon.logs().contains("starting it again in 1s"));

    assert_eq!(tailnet.filter_dirs().len(), 2);
    let (status, body) = daemon.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{body}");
    assert!(!process_alive(blog));
    assert_eq!(tailnet.filter_dirs().len(), 1);

    daemon.stop();
    assert!(!process_alive(restarted));
    assert_eq!(tailnet.filter_dirs(), Vec::<PathBuf>::new());

    // A restart brings it back.
    let daemon = harness.daemon_with(&bucket, tailnet.config(true));
    let pid = wait_until("shop's filter", TIMEOUT, || {
        app(&daemon, "shop")["outbound"]["pid"].as_u64()
    });
    wait_until("shop to be ready", TIMEOUT, || {
        (app(&daemon, "shop")["instances"][0]["ready"] == true).then_some(())
    });
    assert_eq!(fetch(&daemon, "shop", &url)["status"], 200);

    // Losing the Bucket lease ends it with the Instances.
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"successor","expiresAt":99999999999999}"#,
    );
    wait_until("the filter to end", 2 * TIMEOUT, || {
        (!process_alive(pid as u32)).then_some(())
    });
}

#[test]
fn an_app_takes_the_filter_up_or_drops_it_at_its_next_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let url = format!("http://localhost:{}/hello", origin.http);
    let version = |daemon: &Daemon| app(daemon, "shop")["version"].clone();
    let settled = |daemon: &Daemon, filtered: bool| {
        wait_until("shop to be ready", TIMEOUT, || {
            (app(daemon, "shop")["instances"][0]["ready"] == true).then_some(())
        });
        assert_eq!(app(daemon, "shop").get("outbound").is_some(), filtered);
        assert_eq!(has_filter_recorded(&bucket, "shop"), filtered);
        assert_eq!(fetch(daemon, "shop", &url)["status"], 200);
    };

    let mut daemon = harness.daemon_with(&bucket, tailnet.config(false));
    deploy(&daemon, "shop");
    let without = version(&daemon);
    settled(&daemon, false);
    daemon.stop();

    let mut daemon = harness.daemon_with(&bucket, tailnet.config(true));
    settled(&daemon, false);
    let (status, body) = daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{body}");
    settled(&daemon, false);
    assert_eq!(version(&daemon), without);
    daemon.commit_artifact("shop", caller());
    settled(&daemon, true);
    let with = version(&daemon);
    assert_ne!(with, without);
    // The socket's path is no part of the Version.
    daemon.stop();
    let mut daemon = harness.daemon_with(&bucket, tailnet.config(false));
    settled(&daemon, true);
    assert_eq!(version(&daemon), with);
    let pid = filter_pid(&daemon, "shop");

    daemon.commit_artifact("shop", caller());
    settled(&daemon, false);
    assert_eq!(version(&daemon), without);
    wait_until("the filter to end", TIMEOUT, || {
        (!process_alive(pid)).then_some(())
    });
    daemon.stop();
}

/// KV, Durable Objects and another Worker of the App never touch the filter,
/// with no Sandbox or in one that leaves workerd only the ports it needs.
#[test]
fn bindings_work_without_the_filter() {
    let worker = |content: &str, config: Value| json!({ "module": { "name": "worker.js", "content": content }, "config": config });
    let main = worker(
        r#"
export class Counter {
  constructor(state) { this.state = state; }
  async fetch() {
    const n = ((await this.state.storage.get("n")) ?? 0) + 1;
    await this.state.storage.put("n", n);
    return new Response(String(n));
  }
}
export default {
  async fetch(request, env) {
    await env.CACHE.put("key", "value");
    await env.PHOTOS.put("photo", "bytes");
    return Response.json({
      kv: await env.CACHE.get("key"),
      r2: await (await env.PHOTOS.get("photo")).text(),
      d1: (await env.DB.prepare("SELECT 1 AS one").first()).one,
      object: await (await env.COUNTER.get(env.COUNTER.idFromName("a")).fetch("http://x/")).text(),
      worker: await (await env.OTHER.fetch("http://100.64.0.1/")).text(),
    });
  },
};
"#,
        json!({
            "compatibility_date": "2026-09-01",
            "kv_namespaces": [{ "binding": "CACHE", "id": "cache" }],
            "r2_buckets": [{ "binding": "PHOTOS", "bucket_name": "photos" }],
            "d1_databases": [{ "binding": "DB", "database_name": "main", "database_id": "main" }],
            "durable_objects": { "bindings": [{ "name": "COUNTER", "class_name": "Counter" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Counter"] }],
            "services": [{ "binding": "OTHER", "service": "other" }],
        }),
    );
    let other = worker(
        r#"export default { fetch: () => new Response("other") };"#,
        json!({ "compatibility_date": "2026-09-01" }),
    );
    bindings_work("none", &main, &other);
    match harness::sandbox_mode().as_str() {
        "none" => println!("SKIPPED bindings_work_without_the_filter: the Sandbox is off"),
        mode => bindings_work(mode, &main, &other),
    }
}

fn bindings_work(sandbox: &str, main: &Value, other: &Value) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            sandbox: Some(sandbox.into()),
            ..tailnet.config(true)
        },
    );
    daemon.create_app("shop");
    let workers = [("shop", main), ("other", other)]
        .map(|(script, artifact)| json!({ "script": script, "artifact": daemon.stage(artifact.clone()) }));
    let commit = json!({ "workers": workers, "defaultScript": "shop" });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    // Without the filter only the bindings are left.
    signal(filter_pid(&daemon, "shop"), libc::SIGSTOP);
    let (status, body) = daemon.app_get("shop", "/");
    signal(filter_pid(&daemon, "shop"), libc::SIGCONT);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        json!({ "kv": "value", "r2": "bytes", "d1": 1, "object": "1", "worker": "other" })
    );
}

/// Whether test daemons run with the Sandbox, without which organismd refuses a
/// declared destination; says so when a test skips, and fails it when
/// `ORGANISM_REQUIRE_SANDBOX` is `1`.
fn can_declare(test: &str) -> bool {
    if harness::sandbox_mode() == "landlock" {
        return true;
    }
    assert!(
        std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref() != Ok("1"),
        "{test}: the sandbox is required, but it is off"
    );
    println!("SKIPPED {test}: the Sandbox is off");
    false
}

/// Commits `caller` as both Workers of `name`, which declares `outbound`.
fn declare(daemon: &Daemon, name: &str, outbound: Value) -> (u16, String) {
    let artifact = daemon.stage(caller());
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{name}/commit"),
        Some(json!({
            "workers": [
                { "script": name, "artifact": artifact, "service": {} },
                { "script": format!("{name}-two"), "artifact": artifact, "service": {} },
            ],
            "defaultScript": name,
            "outbound": outbound,
        })),
    );
    (status, body.to_string())
}

#[test]
fn the_tailnet_policy_of_the_committed_apps_prints_through_the_api() {
    if !can_declare("the_tailnet_policy_of_the_committed_apps_prints_through_the_api") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let daemon = harness.daemon_with(&bucket, tailnet.config(true));
    daemon.create_app("reports");
    let (status, body) = declare(&daemon, "reports", json!([]));
    assert_eq!(status, 200, "{body}");
    daemon.create_app("shop");
    let outbound = json!([{ "worker": "reports" }, { "machine": "db", "ports": [5432] }]);
    let (status, body) = declare(&daemon, "shop", outbound);
    assert_eq!(status, 200, "{body}");
    // A gated Worker's claims reach the policy.
    let artifact = daemon.stage(caller());
    let access = json!({ "version": 1, "policyCount": 1, "requiresCaps": true,
        "digest": "b90ebe90b5390498c3d38554b7e1d795f4467aa75571d7878ae535f3234aeb7e",
        "policy": r#"{"version":1,"policies":[{"include":[{"kind":"everyone"}],"require":[],"exclude":[]}]}"# });
    let request = json!({
        "workers": [
            { "script": "gated", "artifact": artifact, "service": {}, "access": access },
        ],
        "defaultScript": "gated",
    });
    daemon.create_app("gated");
    let (status, body) = daemon.request("POST", "/apps/gated/commit", Some(request));
    assert_eq!(status, 200, "{body}");
    // An App with no Commit yet adds nothing.
    daemon.create_app("later");

    let print = || {
        let printed = daemon.organismctl(&["tailnet", "policy"]);
        assert!(printed.status.success(), "{printed:?}");
        String::from_utf8(printed.stdout).unwrap()
    };
    let policy = print();
    for line in [
        r#"{ "src": ["tag:organism-app"], "dst": ["tag:organism-app"], "ip": ["tcp:443"] },"#,
        r#"// { "src": ["tag:organism-app"], "dst": ["FILL-IN"], "ip": ["tcp:5432"] },"#,
        "// Worker reports-two of App reports:",
        "Apps gated, reports, shop share tag:organism-app",
        r#""dst": ["tag:organism-app"], "app": { "organism.dev/cap/access": [{ "v": 1, "app": "gated", "worker": "gated", "service": "FILL-IN" }] } },"#,
    ] {
        assert!(policy.contains(line), "{line}\n{policy}");
    }
    assert!(!policy.contains("later"), "{policy}");
    assert_eq!(print(), policy);
}

#[test]
fn an_organism_without_tailscale_has_no_tailnet_policy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let printed = daemon.organismctl(&["tailnet", "policy"]);
    assert!(!printed.status.success(), "{printed:?}");
    let said = String::from_utf8_lossy(&printed.stderr);
    assert!(said.contains("409"), "{said}");
}

fn recorded_outbound(bucket: &TestBucket, name: &str) -> Value {
    let record = bucket.get(&format!("_organism/apps/{name}.json")).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    record["deployed"]["outbound"].clone()
}

/// An echo server, which answers with what it is sent first.
fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut ping = [0; 4];
            if stream.read_exact(&mut ping).is_ok() {
                let _ = stream.write_all(b"pong");
                let _ = stream.read(&mut ping);
            }
        }
    });
    port
}

#[test]
fn an_app_calls_only_the_tailnet_destinations_it_declares() {
    if !can_declare("an_app_calls_only_the_tailnet_destinations_it_declares") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let peer = |name: &str, address: &str, routes: &[&str]| {
        json!({
            "DNSName": format!("{name}.fake-tailnet.ts.net."),
            "TailscaleIPs": [address],
            "AllowedIPs": routes,
            "InNetworkMap": true,
        })
    };
    tailnet.tailscaled.set_tailnet(&json!({
        "peers": {
            "nodekey:db": peer("db", "100.64.0.2", &[]),
            // The host of `svc:reports`, and this host's own node.
            "nodekey:host": peer("host", "100.64.0.3", &["100.64.0.3/32", "100.99.0.1/32"]),
            "nodekey:node": peer("organism", "100.64.0.4", &[]),
        },
        "dns": { "reports.fake-tailnet.ts.net": ["100.99.0.1"] },
        "listeners": {
            "100.64.0.2 5432": echo(),
            "100.64.0.2 80": origin.http,
            "100.99.0.1 443": origin.https,
        },
    }));
    let config = || DaemonConfig {
        api_token: Some("break-glass-token-for-this-test-only".into()),
        ..origin.trusted(tailnet.config(true))
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let joined = |daemon: &Daemon, names: &[&str]| {
        for name in names {
            wait_until("the App's machine to serve", TIMEOUT, || {
                (app(daemon, name)["machine"]["state"] == "serving").then_some(())
            });
        }
        wait_until("the node to learn the MagicDNS suffix", TIMEOUT, || {
            let (_, status) = daemon.request("GET", "/status", None);
            status["tailscale"]["magicDnsSuffix"].as_str().map(|_| ())
        });
    };
    let api = daemon.remote.unwrap().port();
    let destinations = json!([
        { "worker": "reports" },
        { "machine": "db", "ports": [80, 5432] },
        { "machine": "organism", "ports": [api] },
    ]);
    for name in ["shop", "blog"] {
        daemon.create_app(name);
    }
    let (status, body) = declare(&daemon, "shop", destinations.clone());
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    let (status, body) = declare(&daemon, "blog", json!([]));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    assert_eq!(recorded_outbound(&bucket, "shop"), destinations);
    assert_eq!(recorded_outbound(&bucket, "blog"), Value::Null);
    joined(&daemon, &["shop", "blog"]);

    let reports = "https://reports.fake-tailnet.ts.net";
    let calls_reach = |daemon: &Daemon| {
        for url in [
            format!("{reports}/identity"),
            "https://reports/identity".into(),
        ] {
            let identity = call(daemon, "shop", "identity", &[("url", &url)]);
            let host = url.split('/').nth(2).unwrap();
            assert_eq!(
                identity,
                json!({ "host": host, "forged": [], "custom": "kept" }),
                "{}",
                daemon.logs()
            );
        }
        let socket = call(daemon, "shop", "ws", &[("url", &format!("{reports}/ws"))]);
        assert_eq!(socket, json!({ "status": 101, "data": "echo hi" }));
        for address in ["db:5432", "db.fake-tailnet.ts.net:5432"] {
            let answer = call(daemon, "shop", "talk", &[("address", address)]);
            assert_eq!(answer, json!({ "body": "pong" }), "{address}");
        }
        let plain = call(daemon, "shop", "identity", &[("url", "http://db/identity")]);
        assert_eq!(plain["forged"], json!([]));
    };
    calls_reach(&daemon);
    // From its other Worker too.
    let port = app(&daemon, "shop")["port"].as_u64().unwrap();
    let answer = try_http_get(
        &format!("127.0.0.1:{port}"),
        "shop-two.fake-tailnet.ts.net",
        "/?op=talk&address=db:5432",
        Some(TIMEOUT),
    )
    .unwrap();
    assert_eq!(answer.body, r#"{"body":"pong"}"#);

    // Every call left from shop's own machine.
    let dials = || tailnet.tailscaled.events_named("dial");
    assert!(!dials().is_empty());
    for dial in dials() {
        let statedir = dial["statedir"].as_str().unwrap();
        assert!(statedir.ends_with("/apps/shop/tailscale"), "{dial}");
    }

    let before = dials().len();
    let refused = |name: &str, url: &str| fetch(&daemon, name, url)["refused"].clone();
    for (name, url, reason) in [
        ("blog", format!("{reports}/hello"), "tailnet"),
        (
            "blog",
            "http://db.fake-tailnet.ts.net/hello".into(),
            "tailnet",
        ),
        ("shop", "http://host.fake-tailnet.ts.net/".into(), "tailnet"),
        (
            "shop",
            "http://db.fake-tailnet.ts.net:81/".into(),
            "tailnet",
        ),
        ("shop", "http://100.64.0.2/hello".into(), "tailnet"),
        ("shop", format!("http://organism:{api}/"), "api"),
    ] {
        assert_eq!(refused(name, &url), reason, "{name} {url}");
    }
    // No raw connection to a Worker, whose headers nobody would check.
    let raw = call(&daemon, "shop", "talk", &[("address", "reports:443")]);
    assert!(raw["error"].is_string(), "{raw}");
    assert_eq!(
        app(&daemon, "shop")["outbound"]["refused"]["workerConnect"],
        1
    );
    assert_eq!(dials().len(), before);

    // A restart finds the declaration in the record.
    daemon.stop();
    let mut daemon = harness.daemon_with(&bucket, config());
    joined(&daemon, &["shop"]);
    wait_until("shop to be ready", TIMEOUT, || {
        (app(&daemon, "shop")["instances"][0]["ready"] == true).then_some(())
    });
    calls_reach(&daemon);

    // A Commit without a destination ends the calls to it, in the same filter.
    let filter = filter_pid(&daemon, "shop");
    let (status, body) = declare(&daemon, "shop", json!([{ "worker": "reports" }]));
    assert_eq!(status, 200, "{body}");
    let before = dials().len();
    let gone = fetch(&daemon, "shop", "http://db.fake-tailnet.ts.net/hello");
    assert_eq!(gone["refused"], "tailnet", "{gone}");
    assert_eq!(dials().len(), before);
    assert_eq!(filter_pid(&daemon, "shop"), filter);
    assert_eq!(
        fetch(&daemon, "shop", &format!("{reports}/hello"))["status"],
        200
    );
    daemon.stop();

    // A record with a declaration restores where a Commit with one would be
    // refused, and the destination is refused instead.
    for (app_machines, sandbox) in [(false, None), (true, Some("none".to_string()))] {
        let mut daemon = harness.daemon_with(
            &bucket,
            DaemonConfig {
                sandbox,
                ..origin.trusted(tailnet.config(app_machines))
            },
        );
        joined(&daemon, &["shop"]);
        wait_until("shop to be ready", TIMEOUT, || {
            (app(&daemon, "shop")["instances"][0]["ready"] == true).then_some(())
        });
        let gone = fetch(&daemon, "shop", &format!("{reports}/hello"));
        assert_eq!(gone["refused"], "tailnet", "{gone}");
        daemon.stop();
    }
}

/// An HTTP server that says `name` to every request on a connection, until
/// `silent` is set: then it goes on reading, and never answers.
fn callee(name: &'static str, silent: Arc<AtomicBool>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, silent) = (stream.unwrap(), silent.clone());
            thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") && !silent.load(Ordering::SeqCst) {
                        head.clear();
                        let length = name.len();
                        let answer =
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{name}");
                        let _ = stream.write_all(answer.as_bytes());
                    }
                }
            });
        }
    });
    port
}

#[test]
fn a_kept_connection_is_used_only_while_its_destination_has_the_address() {
    if !can_declare("a_kept_connection_is_used_only_while_its_destination_has_the_address") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let origin = Origin::start();
    let gone = Arc::new(AtomicBool::new(false));
    let listeners = json!({
        "100.64.0.2 80": callee("before", gone.clone()),
        "100.64.0.5 80": callee("after", Arc::default()),
        "100.99.0.1 443": origin.https,
    });
    let db_at = |address: &str| {
        let peer = |name: &str, address: &str, routes: &[&str]| {
            json!({
                "DNSName": format!("{name}.fake-tailnet.ts.net."),
                "TailscaleIPs": [address],
                "AllowedIPs": routes,
                "InNetworkMap": true,
            })
        };
        tailnet.tailscaled.set_tailnet(&json!({
            "peers": {
                "nodekey:db": peer("db", address, &[]),
                "nodekey:host": peer("host", "100.64.0.3", &["100.99.0.1/32"]),
            },
            "dns": { "reports.fake-tailnet.ts.net": ["100.99.0.1"] },
            "listeners": listeners,
        }));
    };
    db_at("100.64.0.2");
    let daemon = harness.daemon_with(&bucket, origin.trusted(tailnet.config(true)));
    daemon.create_app("shop");
    let destinations = json!([{ "machine": "db", "ports": [80] }, { "worker": "reports" }]);
    let (status, body) = declare(&daemon, "shop", destinations);
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    wait_until("the App's machine to serve", TIMEOUT, || {
        (app(&daemon, "shop")["machine"]["state"] == "serving").then_some(())
    });
    let dials = || -> Vec<String> {
        (tailnet.tailscaled.events_named("dial").iter())
            .map(|dial| dial["address"].as_str().unwrap().to_string())
            .collect()
    };
    let db = || fetch(&daemon, "shop", "http://db.fake-tailnet.ts.net/")["body"].clone();

    // Calls in a row share a connection, to a Service too.
    for _ in 0..3 {
        let reports = "https://reports.fake-tailnet.ts.net/hello";
        assert_eq!(fetch(&daemon, "shop", reports)["status"], 200);
    }
    assert_eq!(dials(), ["100.99.0.1 443"]);
    for _ in 0..3 {
        assert_eq!(db(), "before");
    }
    assert_eq!(dials(), ["100.99.0.1 443", "100.64.0.2 80"]);

    // The machine joined again as another device: nothing ends the connection
    // to the old one, and nothing answers on it.
    gone.store(true, Ordering::SeqCst);
    db_at("100.64.0.5");
    assert_eq!(db(), "after");
    assert_eq!(db(), "after");
    assert_eq!(dials()[2..], ["100.64.0.5 80"]);
}

#[test]
fn a_declaration_nothing_would_enforce_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailnet = Tailnet::new();
    let destinations = || json!([{ "machine": "db", "ports": [5432] }]);
    let refused = |daemon: &Daemon, outbound: Value, expected: u16, why: &str| {
        let (status, body) = declare(daemon, "shop", outbound);
        assert_eq!(status, expected, "{body}");
        assert!(body.contains(why), "{body}");
    };
    let supported = |daemon: &Daemon| {
        let (_, status) = daemon.request("GET", "/status", None);
        status["workerdCommitOutbound"].clone()
    };

    // An App from before the setting has no machine to call from.
    let mut daemon = harness.daemon_with(&bucket, tailnet.config(false));
    daemon.create_app("shop");
    let sandboxed = harness::sandbox_mode() == "landlock";
    if sandboxed {
        refused(&daemon, destinations(), 409, "tailscale.appMachines");
    }
    assert_eq!(supported(&daemon), false);
    let (status, body) = declare(&daemon, "shop", json!([]));
    assert_eq!(status, 200, "{body}");
    daemon.stop();

    let mut daemon = harness.daemon_with(&bucket, tailnet.config(true));
    assert_eq!(supported(&daemon), sandboxed);
    for (outbound, why) in [
        (
            json!([{ "machine": "db" }]),
            "outbound[0]: a `machine` needs",
        ),
        (json!([{ "worker": "svc:reports" }]), "outbound[0]: "),
    ] {
        refused(&daemon, outbound, 400, why);
    }
    assert_eq!(recorded_outbound(&bucket, "shop"), Value::Null);
    // The Commit that declares one gives the App its machine.
    if sandboxed {
        let (status, body) = declare(&daemon, "shop", destinations());
        assert_eq!(status, 200, "{body}");
        wait_until("the App's machine to serve", TIMEOUT, || {
            (app(&daemon, "shop")["machine"]["state"] == "serving").then_some(())
        });
    }
    daemon.stop();

    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            sandbox: Some("none".into()),
            ..tailnet.config(true)
        },
    );
    assert_eq!(supported(&daemon), false);
    refused(&daemon, destinations(), 409, "Landlock sandbox");
}
