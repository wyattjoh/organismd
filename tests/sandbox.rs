//! Instances confined by the Landlock sandbox (ADR 0011): a Worker reaches what
//! it needs and the outside world, but not its own Instance,
//! another App's Instances or organismd's TCP API, and a sandboxed App still
//! Rolls and restarts. The tests need Landlock ABI 9 and skip, saying so, without it;
//! `ORGANISM_REQUIRE_SANDBOX=1` makes a skip a failure.

mod harness;

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts;
use harness::{
    CLIENT_SECRET, Daemon, DaemonConfig, FakePublic, FakeTailscaleApi, FakeTailscaled, Harness,
    counter, free_port, process_no_new_privs, signal, try_http_get, wait_until,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether this host can run the sandbox; says why a test skips when it
/// can't, and fails it when `ORGANISM_REQUIRE_SANDBOX` is `1`.
fn sandbox_available(test: &str) -> bool {
    let abi = harness::landlock_abi();
    if abi.is_some_and(|abi| abi >= 9) {
        return true;
    }
    let why = match abi {
        Some(abi) => format!("the kernel has Landlock ABI {abi}, older than 9"),
        None => "the kernel has no Landlock".to_string(),
    };
    assert!(
        std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref() != Ok("1"),
        "{test}: the sandbox is required, but {why}"
    );
    println!("SKIPPED {test}: {why}");
    false
}

fn sandboxed(harness: &Harness, bucket: &harness::TestBucket, config: DaemonConfig) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            sandbox: Some("landlock".to_string()),
            ..config
        },
    )
}

/// A Worker that fetches the URL in its `url` query parameter and answers
/// `reached <status>`, or `failed <error>` when the fetch fails.
fn probe() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export default {
  async fetch(request) {
    const url = new URL(request.url).searchParams.get("url");
    try {
      const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
      return new Response(`reached ${response.status}`);
    } catch (error) {
      return new Response(`failed ${error}`);
    }
  },
};
"#,
        },
        "config": { "compatibility_date": "2026-09-01" },
    })
}

/// What App `app`'s probe answers when it fetches `url`.
fn probe_from(daemon: &Daemon, app: &str, url: &str) -> String {
    let encoded: String = url
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect();
    let (status, body) = daemon.app_get(app, &format!("/?url={encoded}"));
    assert_eq!(status, 200, "{body}\n{}", daemon.logs());
    body
}

/// A plain HTTP server outside organismd, answering `outside` to every
/// request, on a port outside `portRange`.
fn outside_listener() -> u16 {
    let port = free_port();
    listen_outside(&format!("127.0.0.1:{port}"));
    port
}

/// Serves `outside` to every request on `address`.
fn listen_outside(address: &str) {
    let listener = TcpListener::bind(address).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            // The whole request: closing on unread bytes resets the connection.
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                    _ => break,
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\noutside",
            );
        }
    });
}

fn only_instance(app: &Value) -> &Value {
    let nodes = app["instances"].as_array().unwrap();
    assert_eq!(nodes.len(), 1, "{app}");
    &nodes[0]
}

#[test]
fn a_worker_reaches_the_outside_but_no_other_app_or_the_api() {
    if !sandbox_available("a_worker_reaches_the_outside_but_no_other_app_or_the_api") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = sandboxed(
        &harness,
        &bucket,
        DaemonConfig {
            api_token: Some("token".to_string()),
            // Only beta's Instances may reach the API.
            sandbox_api_apps: vec!["beta".to_string()],
            secrets_identity: Some(
                age::x25519::Identity::generate()
                    .to_string()
                    .expose_secret()
                    .to_string(),
            ),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("alpha");
    daemon.create_app("beta");
    daemon.commit_artifact("alpha", probe());
    daemon.commit_artifact("beta", probe());
    let get = |name: &str| daemon.request("GET", &format!("/apps/{name}"), None).1;
    let (a, b) = (get("alpha"), get("beta"));
    for app in [&a, &b] {
        let node = only_instance(app);
        assert_eq!(node["sandboxed"], true, "{app}");
        let pid = node["pid"].as_u64().unwrap() as u32;
        assert_eq!(process_no_new_privs(pid), Some(true), "{app}");
    }
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["sandbox"]["mode"], "landlock", "{status}");
    assert!(status["sandbox"]["abi"].as_u64().unwrap() >= 9, "{status}");

    // The outside world answers the Worker.
    let outside = outside_listener();
    let body = probe_from(&daemon, "alpha", &format!("http://127.0.0.1:{outside}/"));
    assert_eq!(body, "reached 200");
    // Another App's Instance answers the test, but not the Worker, on either
    // of its ports; nor does organismd's TCP API.
    let beta_port = b["port"].as_u64().unwrap() as u16;
    let response = try_http_get(
        &format!("127.0.0.1:{beta_port}"),
        "beta.test",
        "/?url=http://127.0.0.1:1/",
        Some(INSTANCE_TIMEOUT),
    )
    .unwrap();
    assert_eq!(response.status, 200, "beta's Instance serves the test");
    let remote = daemon.remote.expect("the daemon serves its TCP API");
    for target in [
        format!("http://127.0.0.1:{beta_port}/"),
        format!("http://127.0.0.1:{}/", beta_port + 1),
        format!("http://{remote}/status"),
    ] {
        let body = probe_from(&daemon, "alpha", &target);
        assert!(body.starts_with("failed"), "{target}: {body}");
    }
    // An App `sandbox.apiApps` names reaches the API, which still wants
    // its bearer token.
    let body = probe_from(&daemon, "beta", &format!("http://{remote}/status"));
    assert_eq!(body, "reached 401");

    // Nor does the Worker's own Instance, whose operator routes check no
    // credentials: it may only bind its slot's ports, and reach the other
    // slot's operator port, where a Roll's other Instance peers.
    let alpha_port = a["port"].as_u64().unwrap() as u16;
    for port in [alpha_port, alpha_port + 1] {
        let target = format!("http://127.0.0.1:{port}/");
        let body = probe_from(&daemon, "alpha", &target);
        assert!(body.starts_with("failed"), "{target}: {body}");
    }
}

/// Only the tunnel reaches `public.pingap.listen`: an Instance that could
/// connect would choose the `Host` and `Cf-Connecting-Ip` Pingap trusts.
#[test]
fn a_worker_cannot_reach_the_public_proxy() {
    if !sandbox_available("a_worker_cannot_reach_the_public_proxy") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let fakes = FakePublic::default();
    let daemon = sandboxed(
        &harness,
        &bucket,
        DaemonConfig {
            public: Some(fakes.config(&["example.com"])),
            env: vec![("PATH".to_string(), fakes.path())],
            ..DaemonConfig::default()
        },
    );
    // The fake Pingap serves nothing, so answer on its address for it.
    listen_outside(&fakes.listen);
    daemon.create_app("alpha");
    daemon.commit_artifact("alpha", probe());

    let response = try_http_get(
        &fakes.listen,
        "alpha.example.com",
        "/",
        Some(INSTANCE_TIMEOUT),
    )
    .expect("the tunnel's side of the host reaches the proxy");
    assert_eq!(response.status, 200);
    for host in ["127.0.0.1", "localhost"] {
        let port = fakes.listen.rsplit_once(':').unwrap().1;
        let body = probe_from(&daemon, "alpha", &format!("http://{host}:{port}/"));
        assert!(body.starts_with("failed"), "{host}: {body}");
    }
}

/// What an Instance's own process, rather than its Worker, may open: given the
/// TCP API's port and the outside listener's, prints one line per attempt.
const SOCKETS: &str = r#"
use strict;
use POSIX ();
my ($api, $outside) = @ARGV;
sub report {
    my ($name, $ok) = @_;
    print "$name: ", $ok ? "ok" : "errno " . ($! + 0), "\n";
}
sub opens {
    my ($name, $domain, $type, $protocol) = @_;
    report($name, socket(my $socket, $domain, $type, $protocol));
}
sub address { pack("S n C4 x8", 2, $_[0], 127, 0, 0, 1) }
sub connects {
    my ($name, $protocol, $port) = @_;
    my $socket;
    report($name, socket($socket, 2, 1, $protocol) && connect($socket, address($port)));
}
# Sends by each syscall that takes flags. MSG_FASTOPEN connects as it sends,
# without the connect syscall; without it, connect first.
my ($sendmsg, $sendmmsg) = (POSIX::uname())[4] eq "x86_64" ? (46, 307) : (211, 269);
sub sends {
    my ($name, $flags, $port) = @_;
    my ($data, $to) = ("x", address($port));
    my $vector = pack("P Q", $data, 1);
    # A struct msghdr, and the length that makes it a struct mmsghdr.
    my $message = pack("P L x4 P Q x16 l x4 x8", $to, length $to, $vector, 1, 0);
    my %calls = (
        sendto => sub { defined send($_[0], $data, $flags, $to) },
        sendmsg => sub { syscall($sendmsg, fileno($_[0]), $message, $flags) == 1 },
        sendmmsg => sub { syscall($sendmmsg, fileno($_[0]), $message, 1, $flags) == 1 },
    );
    for my $call ("sendto", "sendmsg", "sendmmsg") {
        my $socket;
        report("$name by $call", socket($socket, 2, 1, 6)
            && ($flags || connect($socket, $to))
            && $calls{$call}->($socket));
    }
}
# TCP_FASTOPEN_CONNECT puts connect off until the first send.
sub defers {
    my ($name, $port) = @_;
    my $socket;
    report($name, socket($socket, 2, 1, 6)
        && setsockopt($socket, 6, 30, 1)
        && connect($socket, address($port))
        && defined send($socket, "x", 0));
}
connects("default stream to the outside", 0, $outside);
connects("TCP to the outside", 6, $outside);
connects("TCP to the API", 6, $api);
sends("ordinary send to the outside", 0, $outside);
sends("Fast Open to the outside", 0x20000000, $outside);
sends("Fast Open to the API", 0x20000000, $api);
defers("deferred Fast Open to the outside", $outside);
defers("deferred Fast Open to the API", $api);
connects("MPTCP to the API", 262, $api);
opens("MPTCP over IPv6", 10, 1, 262);
opens("default datagram", 2, 2, 0);
opens("UDP", 2, 2, 17);
opens("UDP over IPv6", 10, 2, 17);
opens("SCTP", 2, 1, 132);
opens("default SCTP", 2, 5, 0);
opens("SMC", 2, 1, 256);
opens("SMC's own family", 43, 1, 0);
my $params = "\0" x 120;
report("io_uring", syscall(425, 1, $params) >= 0);
"#;

/// Without the grant on its socket's directory workerd's export fails without
/// a word, so only the count shows that it arrived.
#[test]
fn an_instance_exports_its_spans_from_its_sandbox() {
    if !sandbox_available("an_instance_exports_its_spans_from_its_sandbox") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = sandboxed(&harness, &bucket, DaemonConfig::default());
    daemon.create_app("alpha");
    daemon.commit_artifact("alpha", probe());

    let port = outside_listener();
    probe_from(&daemon, "alpha", &format!("http://127.0.0.1:{port}/"));
    wait_until("the request to be counted", INSTANCE_TIMEOUT, || {
        let (status, body) = daemon.request("GET", "/apps/alpha/metrics", None);
        assert_eq!(status, 200, "{body}");
        (!body["series"].as_array().unwrap().is_empty()).then_some(())
    });
}

/// The executable `name` on `PATH`, its symlinks resolved.
fn on_path(name: &str) -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .find_map(|dir| dir.join(name).canonicalize().ok())
        .unwrap_or_else(|| panic!("{name} is on PATH"))
}

/// The port rules cover TCP sockets only, so an Instance gets no other kind
/// that a TCP listener answers. Nor may it send with Fast Open, even to a port
/// it may connect to, since not every supported kernel checks the port.
#[test]
fn an_instance_opens_only_tcp_and_udp_internet_sockets() {
    use std::os::unix::fs::PermissionsExt as _;

    if !sandbox_available("an_instance_opens_only_tcp_and_udp_internet_sockets") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (api, outside) = (free_port(), outside_listener());
    // A workerd that tries the sockets, confined as it is, before it serves.
    let bin = tempfile::TempDir::new().unwrap();
    let workerd = bin.path().join("workerd");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = serve ]; then\n'{}' - {api} {outside} >\"$HOME/sockets\" 2>&1 <<'EOF'\n{SOCKETS}\nEOF\nfi\nexec '{}' \"$@\"\n",
        on_path("perl").display(),
        on_path("workerd").display(),
    );
    std::fs::write(&workerd, script).unwrap();
    std::fs::set_permissions(&workerd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let daemon = sandboxed(
        &harness,
        &bucket,
        DaemonConfig {
            api_token: Some("token".to_string()),
            api_listen: Some(([127, 0, 0, 1], api).into()),
            env: vec![(
                "PATH".to_string(),
                format!("{}:{path}", bin.path().display()),
            )],
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("alpha");
    daemon.commit_artifact("alpha", probe());

    let (_, app) = daemon.request("GET", "/apps/alpha", None);
    let generation = only_instance(&app)["generation"].as_u64().unwrap();
    let sockets = daemon
        .data_dir
        .join(format!("apps/alpha/nodes/{generation}/sockets"));
    let (refused, forbidden) = (libc::EACCES, libc::EPERM);
    assert_eq!(
        std::fs::read_to_string(sockets).unwrap(),
        format!(
            "default stream to the outside: ok
TCP to the outside: ok
TCP to the API: errno {refused}
ordinary send to the outside by sendto: ok
ordinary send to the outside by sendmsg: ok
ordinary send to the outside by sendmmsg: ok
Fast Open to the outside by sendto: errno {refused}
Fast Open to the outside by sendmsg: errno {refused}
Fast Open to the outside by sendmmsg: errno {refused}
Fast Open to the API by sendto: errno {refused}
Fast Open to the API by sendmsg: errno {refused}
Fast Open to the API by sendmmsg: errno {refused}
deferred Fast Open to the outside: ok
deferred Fast Open to the API: errno {refused}
MPTCP to the API: errno {refused}
MPTCP over IPv6: errno {refused}
default datagram: ok
UDP: ok
UDP over IPv6: ok
SCTP: errno {refused}
default SCTP: errno {refused}
SMC: errno {refused}
SMC's own family: errno {refused}
io_uring: errno {forbidden}
"
        )
    );

    // The Worker still resolves names and reaches the outside.
    let body = probe_from(&daemon, "alpha", &format!("http://localhost:{outside}/"));
    assert_eq!(body, "reached 200", "{}", daemon.logs());
}

/// What an Instance's own process may do with the directory of tailscaled's
/// socket, beside its own data directory: one line per attempt.
const TAILSCALED: &str = r#"
use strict;
use IO::Socket::UNIX;
my ($dir) = @ARGV;
sub report {
    my ($name, $ok) = @_;
    print "$name: ", $ok ? "ok" : "errno " . ($! + 0), "\n";
}
report("list its own directory", opendir(my $own, $ENV{HOME}));
report("list the socket's directory", opendir(my $other, $dir));
report("connect", IO::Socket::UNIX->new(Peer => "$dir/tailscaled.sock"));
report("create", open(my $file, ">", "$dir/created"));
report("remove", unlink("$dir/tailscaled.sock"));
report("list its machine's state", opendir(my $state, "$ENV{HOME}/../../tailscale"));
"#;

/// tailscaled's LocalAPI asks no one who they are, and an Instance has
/// organismd's uid, so only the sandbox keeps it out of the directory.
#[test]
fn an_instance_cannot_reach_tailscaleds_socket() {
    use std::os::unix::fs::PermissionsExt as _;

    if !sandbox_available("an_instance_cannot_reach_tailscaleds_socket") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = tempfile::TempDir::new().unwrap();
    let bin = tempfile::TempDir::new().unwrap();
    let workerd = bin.path().join("workerd");
    let real = on_path("workerd");
    let write_workerd = |before: &str| {
        let script = format!("#!/bin/sh\n{before}exec '{}' \"$@\"\n", real.display());
        std::fs::write(&workerd, script).unwrap();
        std::fs::set_permissions(&workerd, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_workerd("");
    let config = |read_paths| DaemonConfig {
        sandbox: Some("landlock".to_string()),
        sandbox_read_paths: read_paths,
        tailscale: Some(json!({
            "tags": ["tag:organism"], "apiUrl": api.url, "appMachines": true,
        })),
        env: vec![
            (
                "PATH".to_string(),
                format!("{}:{}", bin.path().display(), fake.path()),
            ),
            (
                "XDG_RUNTIME_DIR".to_string(),
                runtime.path().display().to_string(),
            ),
            (
                "ORGANISM_TAILSCALE_CLIENT_SECRET".to_string(),
                CLIENT_SECRET.to_string(),
            ),
        ],
        ..DaemonConfig::default()
    };

    // No setting opens it to every Instance.
    let output = harness.daemon_refusal(&bucket, config(vec![runtime.path().to_path_buf()]));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("which holds the tailscaled socket directory"),
        "{stderr}"
    );
    assert_eq!(bucket.get("_organism/lease.json"), None);

    let daemon = harness.daemon_with(&bucket, config(vec![]));
    let socket = wait_until("tailscaled's socket", INSTANCE_TIMEOUT, || {
        let (_, status) = daemon.request("GET", "/status", None);
        (status["tailscale"]["state"] == "Running").then_some(())?;
        let spawn = &fake.events_named("spawn")[0];
        (spawn["args"].as_array().unwrap().iter())
            .find_map(|arg| arg.as_str()?.strip_prefix("--socket="))
            .map(std::path::PathBuf::from)
    });
    let dir = socket.parent().unwrap();
    // A workerd that tries the directory, confined as it is, before it serves.
    write_workerd(&format!(
        "if [ \"$1\" = serve ]; then\n'{}' - '{}' >\"$HOME/tailscaled\" 2>&1 <<'EOF'\n{TAILSCALED}\nEOF\nfi\n",
        on_path("perl").display(),
        dir.display(),
    ));
    daemon.create_app("alpha");
    daemon.commit_artifact("alpha", probe());
    // Again, now that the App's machine has its state beside the Instance's.
    let state = daemon.data_dir.join("apps/alpha/tailscale");
    wait_until("the machine's state", INSTANCE_TIMEOUT, || {
        state.exists().then_some(())
    });
    daemon.commit_artifact("alpha", probe());

    let (_, app) = daemon.request("GET", "/apps/alpha", None);
    let generation = only_instance(&app)["generation"].as_u64().unwrap();
    assert_eq!(generation, 1);
    let tried = daemon
        .data_dir
        .join(format!("apps/alpha/nodes/{generation}/tailscaled"));
    let refused = libc::EACCES;
    assert_eq!(
        std::fs::read_to_string(tried).unwrap(),
        format!(
            "list its own directory: ok
list the socket's directory: errno {refused}
connect: errno {refused}
create: errno {refused}
remove: errno {refused}
list its machine's state: errno {refused}
"
        )
    );
    // Outside the sandbox the same user reaches it.
    std::os::unix::net::UnixStream::connect(&socket).unwrap();
}

/// An Instance reaches its own App's Outbound filter and nothing else in the
/// directory of private sockets: a call another App's filter made would count
/// as that App's, and might be allowed more.
#[test]
fn an_instance_reaches_only_its_own_apps_outbound_filter() {
    use std::os::unix::fs::PermissionsExt as _;

    if !sandbox_available("an_instance_reaches_only_its_own_apps_outbound_filter") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = tempfile::TempDir::new().unwrap();
    let bin = tempfile::TempDir::new().unwrap();
    let workerd = bin.path().join("workerd");
    let real = on_path("workerd");
    let write_workerd = |before: &str| {
        let script = format!("#!/bin/sh\n{before}exec '{}' \"$@\"\n", real.display());
        std::fs::write(&workerd, script).unwrap();
        std::fs::set_permissions(&workerd, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_workerd("");
    let daemon = sandboxed(
        &harness,
        &bucket,
        DaemonConfig {
            tailscale: Some(json!({
                "tags": ["tag:organism"], "apiUrl": api.url, "appMachines": true,
            })),
            env: vec![
                (
                    "PATH".into(),
                    format!("{}:{}", bin.path().display(), fake.path()),
                ),
                (
                    "XDG_RUNTIME_DIR".into(),
                    runtime.path().display().to_string(),
                ),
                (
                    "ORGANISM_TAILSCALE_CLIENT_SECRET".into(),
                    CLIENT_SECRET.into(),
                ),
            ],
            ..DaemonConfig::default()
        },
    );
    // The directory of each socket: a filter's `out-…`, a machine's `app-…`.
    let sockets = |prefix: &'static str| -> Vec<std::path::PathBuf> {
        (std::fs::read_dir(runtime.path()).unwrap())
            .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(prefix)
            })
            .filter(|path| path.join("s").exists())
            .collect()
    };
    let machines = |count| {
        wait_until("the machines' sockets", INSTANCE_TIMEOUT, || {
            Some(sockets("app-")).filter(|dirs| dirs.len() == count)
        })
    };
    for app in ["other", "shop"] {
        daemon.create_app(app);
    }
    daemon.commit_artifact("other", probe());
    let other = sockets("out-").pop().unwrap();
    machines(1);
    daemon.commit_artifact("shop", probe());
    let own = (sockets("out-").into_iter())
        .find(|dir| *dir != other)
        .unwrap();
    let machines = machines(2);

    // shop's next Instance tries both, and both Apps' machines, confined as it is, before it serves.
    let script = r#"
use IO::Socket::UNIX;
for (@ARGV) {
    print "list: ", (opendir(my $dir, $_) ? "ok" : "errno " . ($! + 0)), "\n";
    print "connect: ", (IO::Socket::UNIX->new(Peer => "$_/s") ? "ok" : "errno " . ($! + 0)), "\n";
    print "remove: ", (unlink("$_/s") ? "ok" : "errno " . ($! + 0)), "\n";
}
"#;
    write_workerd(&format!(
        "if [ \"$1\" = serve ]; then\n'{}' - '{}' '{}' '{}' '{}' >\"$HOME/tried\" 2>&1 <<'EOF'\n{script}\nEOF\nfi\n",
        on_path("perl").display(),
        own.display(),
        other.display(),
        machines[0].display(),
        machines[1].display(),
    ));
    daemon.commit_artifact("shop", probe());
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    let generation = only_instance(&app)["generation"].as_u64().unwrap();
    let tried = daemon
        .data_dir
        .join(format!("apps/shop/nodes/{generation}/tried"));
    let refused = libc::EACCES;
    assert_eq!(
        std::fs::read_to_string(tried).unwrap(),
        format!(
            "list: errno {refused}\nconnect: ok\nremove: errno {refused}\n{}",
            format!("list: errno {refused}\nconnect: errno {refused}\nremove: errno {refused}\n")
                .repeat(3)
        )
    );

    // The filter is confined as well, and still makes the App's calls.
    let filter = app["outbound"]["pid"].as_u64().unwrap() as u32;
    assert_eq!(process_no_new_privs(filter), Some(true));
    let url = format!("http://127.0.0.1:{}/", outside_listener());
    assert_eq!(probe_from(&daemon, "shop", &url), "reached 200");
}

/// A daemon config that gives each App a machine, and so an Outbound filter.
fn app_machines(api: &FakeTailscaleApi, path: String, runtime: &std::path::Path) -> DaemonConfig {
    DaemonConfig {
        tailscale: Some(json!({
            "tags": ["tag:organism"], "apiUrl": api.url, "appMachines": true,
        })),
        env: vec![
            ("PATH".into(), path),
            ("XDG_RUNTIME_DIR".into(), runtime.display().to_string()),
            (
                "ORGANISM_TAILSCALE_CLIENT_SECRET".into(),
                CLIENT_SECRET.into(),
            ),
        ],
        ..DaemonConfig::default()
    }
}

/// The port of the test store.
fn store_port() -> u16 {
    let endpoint = std::env::var("ORGANISM_TEST_S3_ENDPOINT").unwrap();
    endpoint.rsplit_once(':').unwrap().1.parse().unwrap()
}

/// What an Instance's own process may connect to, one line per attempt. A port
/// nobody listens on is open too: the connection got past the sandbox.
const PORTS: &str = r#"
use strict;
use Errno qw(ECONNREFUSED);
use Socket;
my %port = @ARGV;
sub report {
    my ($name, $ok) = @_;
    print "$name: ", $ok || $! == ECONNREFUSED ? "open" : "errno " . ($! + 0), "\n";
}
print "localhost: ", gethostbyname("localhost") ? "resolved" : "unknown", "\n";
for my $name (sort keys %port) {
    socket(my $tcp, PF_INET, SOCK_STREAM, 0) or die;
    report($name, connect($tcp, sockaddr_in($port{$name}, INADDR_LOOPBACK)));
}
socket(my $udp, PF_INET, SOCK_DGRAM, 0) or die;
report("outside over UDP", send($udp, "x", 0, sockaddr_in($port{outside}, INADDR_LOOPBACK)));
"#;

/// Native code in an Instance behind its App's Outbound filter connects only
/// where workerd itself does, whoever starts the Instance; once the App drops
/// the filter, wherever any other Instance may.
#[test]
fn an_instance_behind_its_filter_connects_only_where_workerd_does() {
    use std::os::unix::fs::PermissionsExt as _;

    if !sandbox_available("an_instance_behind_its_filter_connects_only_where_workerd_does") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let tailscale = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = tempfile::TempDir::new().unwrap();
    let data = tempfile::TempDir::new().unwrap();
    let bin = tempfile::TempDir::new().unwrap();
    let (api, outside) = (free_port(), outside_listener());
    let workerd = bin.path().join("workerd");
    let real = on_path("workerd");
    let write_workerd = |before: &str| {
        let script = format!("#!/bin/sh\n{before}exec '{}' \"$@\"\n", real.display());
        std::fs::write(&workerd, script).unwrap();
        std::fs::set_permissions(&workerd, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_workerd("");
    let config = |machines: bool| {
        let path = format!("{}:{}", bin.path().display(), fake.path());
        let mut config = app_machines(&tailscale, path, runtime.path());
        config.tailscale.as_mut().unwrap()["appMachines"] = json!(machines);
        DaemonConfig {
            api_token: Some("token".to_string()),
            api_listen: Some(([127, 0, 0, 1], api).into()),
            sandbox_api_apps: vec!["admin".to_string()],
            data_dir: Some(data.path().to_path_buf()),
            ..config
        }
    };
    let instance = |daemon: &Daemon, app: &str| {
        wait_until("the Instance to be ready", INSTANCE_TIMEOUT, || {
            let (_, view) = daemon.request("GET", &format!("/apps/{app}"), None);
            let instance = view["instances"].get(0)?.clone();
            (instance["ready"] == true).then_some(instance)
        })
    };
    // Has the next Instances try the ports as the App's one of `generation`,
    // confined as they are, before they serve.
    let try_ports = |daemon: &Daemon, app: &str, generation: u64| {
        let serving = instance(daemon, app);
        let slot = |generation: u64| 2 * (generation % 2);
        let block =
            serving["publicPort"].as_u64().unwrap() - slot(serving["generation"].as_u64().unwrap());
        write_workerd(&format!(
            "if [ \"$1\" = serve ]; then\n'{}' - api {api} outside {outside} own {} peer {} store {} >\"$HOME/tried\" 2>&1 <<'EOF'\n{PORTS}\nEOF\nfi\n",
            on_path("perl").display(),
            block + slot(generation),
            block + slot(generation + 1) + 1,
            store_port(),
        ));
    };
    let tried = |daemon: &Daemon, app: &str, generation: u64| {
        assert_eq!(instance(daemon, app)["generation"], generation);
        let path = format!("apps/{app}/nodes/{generation}/tried");
        std::fs::read_to_string(daemon.data_dir.join(path)).unwrap()
    };
    let refused = format!("errno {}", libc::EACCES);
    let expected = |api: &str, outside: &str| {
        format!(
            "localhost: resolved
api: {api}
outside: {outside}
own: {refused}
peer: open
store: open
outside over UDP: open
"
        )
    };

    let mut daemon = sandboxed(&harness, &bucket, config(true));
    for (app, api) in [("admin", "open"), ("shop", refused.as_str())] {
        write_workerd("");
        daemon.create_app(app);
        daemon.commit_artifact(app, probe());
        try_ports(&daemon, app, 1);
        daemon.commit_artifact(app, probe());
        assert_eq!(tried(&daemon, app, 1), expected(api, &refused), "{app}");
    }
    // The filter keeps the wider list.
    let url = format!("http://127.0.0.1:{outside}/");
    assert_eq!(probe_from(&daemon, "shop", &url), "reached 200");
    daemon.stop();

    // A restore goes by the record, whatever the setting says now.
    let daemon = sandboxed(&harness, &bucket, config(false));
    assert_eq!(tried(&daemon, "shop", 1), expected(&refused, &refused));
    try_ports(&daemon, "shop", 2);
    daemon.commit_artifact("shop", probe());
    assert_eq!(tried(&daemon, "shop", 2), expected(&refused, "open"));
}

/// The Instance that copies an App's objects connects to the store, as no other
/// does, also for an App without an Outbound filter.
#[test]
fn the_copier_of_an_app_without_a_filter_reaches_only_the_store() {
    use std::os::unix::fs::PermissionsExt as _;

    if !sandbox_available("the_copier_of_an_app_without_a_filter_reaches_only_the_store") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let bin = tempfile::TempDir::new().unwrap();
    let (api, outside) = (free_port(), outside_listener());
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = serve ]; then\n'{}' - api {api} outside {outside} store {} >\"$HOME/tried\" 2>&1 <<'EOF'\n{PORTS}\nEOF\nfi\nexec '{}' \"$@\"\n",
        on_path("perl").display(),
        store_port(),
        on_path("workerd").display(),
    );
    let workerd = bin.path().join("workerd");
    std::fs::write(&workerd, script).unwrap();
    std::fs::set_permissions(&workerd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let config = DaemonConfig {
        api_token: Some("token".to_string()),
        api_listen: Some(([127, 0, 0, 1], api).into()),
        env: vec![("PATH".into(), format!("{}:{path}", bin.path().display()))],
        ..DaemonConfig::default()
    };
    let daemon = sandboxed(&harness, &bucket, config);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", layouts::rooms());
    let address = layouts::serving(&daemon, "shop");
    layouts::ask(&address, "/fill?room=big&megabytes=20");
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert!(app.get("outbound").is_none(), "{app}");
    let generation = &only_instance(&app)["generation"];
    let tried = daemon
        .data_dir
        .join(format!("apps/shop/nodes/{generation}/tried"));
    let tried = || std::fs::read_to_string(&tried).unwrap();
    assert!(tried().contains("outside: open\n"), "{}", tried());

    let mut stream = layouts::held_export(&daemon, "shop");
    let refused = format!("errno {}", libc::EACCES);
    assert_eq!(
        tried(),
        format!(
            "localhost: resolved\napi: {refused}\noutside: {refused}\nstore: open\noutside over UDP: open\n"
        )
    );
    layouts::finish_export(&daemon, &mut stream);
    assert!(tried().contains("outside: open\n"), "{}", tried());
}

#[test]
fn a_sandboxed_app_rolls_and_restarts_with_its_durable_objects() {
    if !sandbox_available("a_sandboxed_app_rolls_and_restarts_with_its_durable_objects") {
        return;
    }
    rolls_and_restarts(DaemonConfig::default());
}

/// The same with the few ports an Instance behind a filter may connect to, and
/// the store named by a host workerd has to resolve.
#[test]
fn an_app_behind_its_filter_rolls_and_restarts_with_its_durable_objects() {
    if !sandbox_available("an_app_behind_its_filter_rolls_and_restarts_with_its_durable_objects") {
        return;
    }
    let api = FakeTailscaleApi::start();
    let fake = FakeTailscaled::new("1.102.4");
    let runtime = tempfile::TempDir::new().unwrap();
    rolls_and_restarts(DaemonConfig {
        endpoint: Some(format!("http://localhost:{}", store_port())),
        ..app_machines(&api, fake.path(), runtime.path())
    });
}

fn rolls_and_restarts(config: DaemonConfig) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let filtered = config.tailscale.is_some();
    let daemon = sandboxed(&harness, &bucket, config);
    daemon.create_app("steady");
    daemon.commit_artifact("steady", counter());
    let count = |daemon: &Daemon| -> u64 {
        let (status, body) = daemon.app_get("steady", "/?name=counter-0");
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        body.trim().parse().unwrap()
    };
    for expected in 1..=2 {
        assert_eq!(count(&daemon), expected);
    }

    // A Roll hands the Durable Object to the next generation's Instance, in
    // the block's other slot and its own sandbox.
    let (status, rolled) =
        daemon.request("PATCH", "/apps/steady", Some(json!({ "memoryMb": 192 })));
    assert_eq!(status, 200, "{rolled}\n{}", daemon.logs());
    let node = only_instance(&rolled);
    assert_eq!(node["generation"], 1, "{rolled}");
    assert_eq!(node["sandboxed"], true, "{rolled}");
    assert_eq!(rolled.get("outbound").is_some(), filtered, "{rolled}");
    assert_eq!(count(&daemon), 3);

    // A crash restart starts the Instance again, confined, with its state.
    let pid = node["pid"].as_u64().unwrap();
    signal(pid as u32, libc::SIGKILL);
    let restarted = wait_until("the Instance to restart", INSTANCE_TIMEOUT, || {
        let (_, app) = daemon.request("GET", "/apps/steady", None);
        let node = only_instance(&app).clone();
        (node["pid"] != pid && node["running"] == true && node["ready"] == true).then_some(node)
    });
    assert_eq!(restarted["sandboxed"], true, "{restarted}");
    let restarted_pid = restarted["pid"].as_u64().unwrap() as u32;
    assert_eq!(process_no_new_privs(restarted_pid), Some(true));
    // The killed Instance's Durable Object ownership has to lapse before
    // the cluster hands it to the restarted one (about 20 s), and requests
    // for it get no response until then.
    let deadline = std::time::Instant::now() + INSTANCE_TIMEOUT;
    let mut attempts = 0u64;
    let body = loop {
        attempts += 1;
        let address = daemon.app_address("steady");
        match try_http_get(
            &address,
            &address,
            "/?name=counter-0",
            Some(Duration::from_secs(5)),
        ) {
            Ok(response) if response.status == 200 => break response.body,
            other => assert!(
                std::time::Instant::now() < deadline,
                "the restarted Instance never served its Durable Object: {other:?}\n{}",
                daemon.logs()
            ),
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    // A request that timed out may still have counted, but only once each.
    let count = body.trim().parse::<u64>().unwrap();
    assert!(
        (4..=4 + attempts).contains(&count),
        "{count} after {attempts} attempts"
    );
}

#[test]
fn an_unconfined_organism_says_so() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            sandbox: Some("none".to_string()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("loose");
    daemon.commit_artifact("loose", counter());
    let (_, app) = daemon.request("GET", "/apps/loose", None);
    assert_eq!(only_instance(&app)["sandboxed"], false, "{app}");
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["sandbox"], json!({ "mode": "none", "abi": null }));
    let printed = daemon.organismctl(&["status"]);
    let printed = String::from_utf8_lossy(&printed.stdout);
    assert!(printed.contains("Sandbox: none (warning"), "{printed}");
    assert!(daemon.logs().contains("sandbox.mode is \"none\""));
}

/// Whether this host can reach a public HTTPS origin; says why a test skips
/// when it can't, and fails it when `ORGANISM_REQUIRE_INTERNET` is `1`.
fn internet_available(test: &str) -> bool {
    use std::net::ToSocketAddrs as _;
    let reachable = ("example.com", 443)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .is_some_and(|address| {
            std::net::TcpStream::connect_timeout(&address, Duration::from_secs(5)).is_ok()
        });
    if reachable {
        return true;
    }
    assert!(
        std::env::var("ORGANISM_REQUIRE_INTERNET").as_deref() != Ok("1"),
        "{test}: the internet is required, but example.com:443 is unreachable"
    );
    println!("SKIPPED {test}: example.com:443 is unreachable");
    false
}

/// The explicit `__organism-network` outbound carries workerd's browser CAs,
/// as its implicit internet service does; without them every https:// fetch
/// of a Worker fails with "this client has no TLS configuration".
#[test]
fn a_worker_fetches_a_public_https_origin() {
    if !internet_available("a_worker_fetches_a_public_https_origin") {
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("alpha");
    daemon.commit_artifact("alpha", probe());
    let body = probe_from(&daemon, "alpha", "https://example.com/");
    assert_eq!(body, "reached 200", "{}", daemon.logs());
}
