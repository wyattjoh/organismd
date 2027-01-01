//! What `GET /apps/{name}/metrics` counts for Apps on a real daemon and
//! workerd (ADR 0036), read through the route alone.

mod harness;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use harness::{
    Daemon, DaemonConfig, Harness, HttpResponse, greeter, now_ms, try_http_get, wait_until,
};
use serde_json::{Value, json};

/// Longer than workerd's export delay: whatever was coming has arrived.
const SETTLE: Duration = Duration::from_secs(2);

fn metrics(daemon: &Daemon, app: &str) -> Value {
    let (status, body) = daemon.request("GET", &format!("/apps/{app}/metrics"), None);
    assert_eq!(status, 200, "{body}");
    body
}

/// Every point of the answer, with its series.
fn points(body: &Value) -> impl Iterator<Item = (&Value, &Value)> {
    (body["series"].as_array().unwrap().iter()).flat_map(|series| {
        (series["points"].as_array().unwrap().iter()).map(move |point| (series, point))
    })
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

/// The requests and the errors counted over every series.
fn totals(body: &Value) -> (u64, u64) {
    points(body).fold((0, 0), |(count, errors), (_, point)| {
        (
            count + number(&point["count"]),
            errors + number(&point["errors"]),
        )
    })
}

/// The App's answer once it holds `count` requests.
fn wait_counted(daemon: &Daemon, app: &str, count: u64) -> Value {
    let what = format!("{app} to count {count} requests");
    wait_until(&what, Duration::from_secs(30), || {
        let body = metrics(daemon, app);
        (totals(&body).0 >= count).then_some(body)
    })
}

/// The App's loopback address. A Roll moves it.
fn address(daemon: &Daemon, app: &str) -> String {
    let (status, body) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{body}");
    format!("127.0.0.1:{}", body["port"])
}

fn get(address: &str, path: &str) -> std::io::Result<HttpResponse> {
    try_http_get(address, "app.test", path, Some(Duration::from_secs(30)))
}

/// Asks for `path` and expects `status`.
fn visit(address: &str, path: &str, status: u16) -> HttpResponse {
    let response = get(address, path).unwrap_or_else(|error| panic!("GET {path}: {error}"));
    assert_eq!(response.status, status, "GET {path}: {response:?}");
    response
}

/// Waits until the App answers, with requests that are counted: how many it
/// took.
fn first_answer(address: &str, path: &str) -> u64 {
    let mut asked = 0;
    wait_until("the App to answer", Duration::from_secs(30), || {
        let response = get(address, path).ok()?;
        asked += 1;
        (response.status == 200).then_some(())
    });
    asked
}

/// Commits `workers`, as `(script, artifact)`, the first being the default.
fn commit_workers(daemon: &Daemon, app: &str, workers: [(&str, Value); 2]) {
    let default = workers[0].0.to_owned();
    let workers = workers.map(|(script, artifact)| {
        json!({"artifact": daemon.stage(artifact), "script": script, "service": null, "public": null})
    });
    let (status, body) = daemon.request(
        "POST",
        &format!("/apps/{app}/commit"),
        Some(json!({"workers": workers, "defaultScript": default})),
    );
    assert_eq!(status, 200, "commit: {body}\n{}", daemon.logs());
}

fn worker(code: &str, config: Value) -> Value {
    let mut config = config;
    config["compatibility_date"] = json!("2026-09-01");
    json!({"module": {"name": "worker.js", "content": code}, "config": config})
}

/// The whole response to one request, as the bytes came.
fn raw(mut stream: impl Read + Write, request: &str) -> String {
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

const PRIVATE_SHOP: &str = r#"
class Zzclassmarker extends Error {
  constructor(message) {
    super(message);
    this.name = "Zzclassmarker";
  }
}
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const body = await request.text();
    console.log("zzlogmarker", url.href, body);
    if (url.pathname.endsWith("/throw")) {
      const about = `"zzerrormarker ${body}" at http://zzurlhost.test/zzpath?zzq=1`;
      throw new Zzclassmarker(`failed for ${about} by zzuser@zzmail.test key zzkey123456789`);
    }
    // A DOMException takes any text as its name.
    if (url.pathname.endsWith("/dom")) throw new DOMException("'zzdom' 123", "zz type marker");
    const inner = await env.API.fetch("http://zzcallhost.test/zzcallpath?q=zzcallquery", {
      method: "POST",
      headers: { "x-zzcallheader": "zzcallvalue" },
      body: "zzcallbody",
    });
    await inner.text();
    const seen = [url.hostname, url.pathname, url.search, request.headers.get("x-zzheadername"), body];
    return new Response(seen.join(" "), { headers: { "x-zzanswername": "zzanswervalue" } });
  },
};
"#;

const PRIVATE_API: &str = r#"
export default {
  async fetch(request) {
    console.log("zzlogmarker", await request.text());
    return new Response("zzcallanswer");
  },
};
"#;

/// Every marker the test above plants begins with this.
const MARKER: &str = "zz";

#[test]
fn nothing_a_request_or_a_worker_says_is_in_the_answer() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    let scope = json!({"stack": "shop", "stages": ["prod"], "allow": ["create"]});
    let inside = daemon
        .mint(json!({"name": "shop-ci", "role": "deploy", "scope": scope}))
        .value;
    let observer = daemon
        .mint(json!({"name": "console", "role": "observer"}))
        .value;
    // The App is managed by the `shop` stack, so that its deploy token may read it.
    let (status, lease) = daemon.remote_request(
        "POST",
        "/state/stacks/shop/stages/prod/lease",
        Some(&inside),
        Some(json!({"holder": "a test deploy"})),
    );
    assert_eq!(status, 201, "{lease}");
    let headers = [
        ("Organism-Stack-Lease", lease["token"].as_str().unwrap()),
        ("Organism-Stack", "shop"),
        ("Organism-Stage", "prod"),
    ];
    let (status, body) = daemon.remote_request_with(
        "POST",
        "/apps",
        Some(&inside),
        &headers,
        Some(json!({"name": "shop"})),
    );
    assert_eq!(status, 201, "{body}");
    commit_workers(
        &daemon,
        "shop",
        [
            (
                "shop",
                worker(
                    PRIVATE_SHOP,
                    json!({"services": [{"binding": "API", "service": "shop-api"}]}),
                ),
            ),
            ("shop-api", worker(PRIVATE_API, json!({}))),
        ],
    );

    let app = address(&daemon, "shop");
    wait_until("the App to listen", Duration::from_secs(30), || {
        TcpStream::connect(&app).ok()
    });
    let send = |path: &str| {
        let body = "zzbodymarker";
        let request = format!(
            "POST /zzpathmarker{path}?zzqueryname=zzqueryvalue HTTP/1.1\r\n\
             Host: zzhostmarker.test\r\nX-Zzheadername: zzheadervalue\r\n\
             Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        raw(TcpStream::connect(&app).unwrap(), &request)
    };
    for _ in 0..3 {
        let response = send("").to_lowercase();
        assert!(response.starts_with("http/1.1 200"), "{response}");
        // The Worker was given every marker, and answered with one in a header.
        for marker in [
            "zzhostmarker",
            "zzpathmarker",
            "zzqueryvalue",
            "zzheadervalue",
            "zzbodymarker",
            "x-zzanswername: zzanswervalue",
        ] {
            assert!(response.contains(marker), "{marker}: {response}");
        }
    }
    for _ in 0..2 {
        let response = send("/throw");
        assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    }
    let response = send("/dom");
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");

    // Three answered, each with a service call, and three thrown.
    wait_counted(&daemon, "shop", 9);
    thread::sleep(SETTLE);
    assert_eq!(totals(&metrics(&daemon, "shop")), (9, 3));

    let remote = daemon.remote.expect("TCP API enabled");
    for path in [
        "/apps/shop/metrics",
        "/apps/shop/metrics?worker=shop",
        "/apps/shop/metrics?worker=shop-api",
    ] {
        let local = format!("GET {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\n\r\n");
        let mut answers = vec![raw(UnixStream::connect(&daemon.socket).unwrap(), &local)];
        for token in [&observer, &inside] {
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: organismd\r\nAuthorization: Bearer {token}\r\n\
                 Connection: close\r\n\r\n"
            );
            answers.push(raw(TcpStream::connect(remote).unwrap(), &request));
        }
        // The first is the Unix socket's: an admin's, who reads messages.
        for (role, answer) in answers.into_iter().enumerate() {
            assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
            let said = "failed for <text> at <url> by <email> key <id>";
            assert_eq!(answer.contains(said), role == 0, "{path}: {answer}");
            assert_eq!(
                answer.contains("\"messages\""),
                role == 0,
                "{path}: {answer}"
            );
            // Neither name, which workerd sends as the App set it, is shown.
            let types = r#""types":[{"type":"other","count":3}]"#;
            assert!(answer.contains(types), "{path}: {answer}");
            assert!(answer.contains("\"points\""), "{path}: {answer}");
            assert!(
                !answer.to_lowercase().contains(MARKER),
                "{path} holds a marker: {answer}"
            );
        }
    }
}

#[test]
fn a_roll_keeps_the_versions_apart() {
    const BEFORE: u64 = 20;
    const AFTER: u64 = 15;
    /// workerd may not send what it saw in the last moments of an Instance
    /// that stops (its export delay is 100 ms), so a request the old one
    /// answered this close to its last answer may go uncounted.
    const MAY_LOSE: Duration = Duration::from_millis(500);

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let first = daemon.commit_artifact("shop", greeter("one"));
    let app = address(&daemon, "shop");
    let before = first_answer(&app, "/") + BEFORE - 1;
    for _ in 1..BEFORE {
        assert_eq!(visit(&app, "/", 200).body, "one");
    }
    let counted = totals(&wait_counted(&daemon, "shop", before));
    assert_eq!(counted, (before, 0));

    let done = AtomicBool::new(false);
    let (second, committing, answers, unanswered) = thread::scope(|scope| {
        let traffic = scope.spawn(|| {
            let (mut answers, mut unanswered) = (Vec::new(), 0);
            while !done.load(Ordering::Relaxed) {
                match get(&address(&daemon, "shop"), "/") {
                    Ok(response) if response.status == 200 => {
                        answers.push((Instant::now(), response.body));
                    }
                    _ => unanswered += 1,
                }
                thread::sleep(Duration::from_millis(20));
            }
            (answers, unanswered)
        });
        thread::sleep(Duration::from_secs(1));
        let asked = Instant::now();
        let second = daemon.commit_artifact("shop", greeter("two"));
        let committing = asked..Instant::now();
        thread::sleep(Duration::from_millis(500));
        done.store(true, Ordering::Relaxed);
        let (answers, unanswered) = traffic.join().unwrap();
        (second, committing, answers, unanswered)
    });
    assert_ne!(first, second);
    assert!(
        answers.iter().any(|(at, _)| committing.contains(at)),
        "nothing was answered during the Commit"
    );
    // Only a request that meets the old port as it closes should fail.
    assert!(unanswered <= 3, "{unanswered} went unanswered");
    let app = address(&daemon, "shop");
    for _ in 0..AFTER {
        assert_eq!(visit(&app, "/", 200).body, "two");
    }

    let answered_by = |greeting: &str| {
        (answers.iter())
            .filter(|(_, body)| body == greeting)
            .map(|&(at, _)| at)
            .collect::<Vec<_>>()
    };
    let (old, new) = (answered_by("one"), answered_by("two"));
    assert_eq!(old.len() + new.len(), answers.len(), "{answers:?}");
    let last = *old
        .last()
        .expect("the old Version answered during the Roll");
    let sure = old.iter().filter(|&&at| at + MAY_LOSE < last).count() as u64;
    assert!(sure > 0, "no request the old Version must have counted");

    let by_version = |body: &Value| {
        let mut counts = BTreeMap::<String, u64>::new();
        for (series, point) in points(body) {
            assert_eq!(series["worker"], "shop", "{body}");
            let version = series["version"].as_str().unwrap().to_owned();
            *counts.entry(version).or_default() += number(&point["count"]);
        }
        counts
    };
    let newer = AFTER + new.len() as u64;
    wait_until("both Versions' counts", Duration::from_secs(30), || {
        let counts = by_version(&metrics(&daemon, "shop"));
        (counts.get(&first)? >= &(before + sure) && counts.get(&second)? >= &newer).then_some(())
    });
    thread::sleep(SETTLE);
    let counts = by_version(&metrics(&daemon, "shop"));
    assert_eq!(counts.len(), 2, "{counts:?}");
    // The new Instance never stops, so its count is exact.
    assert_eq!(counts[&second], newer, "{counts:?}");
    // A request the stopping Instance ran but couldn't answer may be counted.
    let most = before + old.len() as u64 + unanswered;
    let counted = counts[&first];
    assert!(
        (before + sure..=most).contains(&counted),
        "{counted} of the old Version, between {} and {most} expected",
        before + sure
    );
    eprintln!(
        "old Version: {} answered beside the Roll, {} of them counted; {unanswered} unanswered",
        old.len(),
        counted - before
    );
}

const MIXED_SHOP: &str = r#"
export default {
  async fetch(request, env) {
    switch (new URL(request.url).pathname) {
      case "/service": return env.API.fetch(request);
      case "/queue": await env.JOBS.send("job"); return new Response("sent");
      case "/wait":
        await new Promise((resolve) => setTimeout(resolve, 500));
        return new Response("waited");
      case "/missing": return new Response("missing", { status: 404 });
      case "/broken": return new Response("broken", { status: 503 });
      case "/throw": throw new Error("thrown");
      default: return new Response("ok");
    }
  },
};
"#;

const MIXED_API: &str = r#"
export default {
  async fetch() { return new Response("api"); },
  async queue(batch) { batch.ackAll(); },
  async scheduled() {},
};
"#;

/// A cron expression for one minute alone, far enough ahead for the Commit
/// that declares it to be done, and when that minute begins.
fn one_cron_run() -> (String, u64) {
    let minute = (now_ms() + 20_000) / 60_000 + 1;
    let expression = format!("{} {} * * *", minute % 60, minute / 60 % 24);
    (expression, minute * 60_000)
}

#[test]
fn mixed_traffic_is_counted_exactly() {
    const OK: u64 = 7;
    const MISSING: u64 = 4;
    const BROKEN: u64 = 3;
    const THROWN: u64 = 2;
    const SERVICE: u64 = 5;
    const MESSAGES: u64 = 6;
    const WAITS: u64 = 9;
    const WAIT_US: f64 = 500_000.0;

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    let (cron, cron_at) = one_cron_run();
    commit_workers(
        &daemon,
        "shop",
        [
            (
                "shop",
                worker(
                    MIXED_SHOP,
                    json!({
                        "services": [{"binding": "API", "service": "shop-api"}],
                        "queues": {"producers": [{"binding": "JOBS", "queue": "jobs"}]},
                    }),
                ),
            ),
            (
                "shop-api",
                worker(
                    MIXED_API,
                    json!({
                        "queues": {"consumers": [
                            {"queue": "jobs", "max_batch_size": 1, "max_batch_timeout": 0},
                        ]},
                        "triggers": {"crons": [cron]},
                    }),
                ),
            ),
        ],
    );
    assert!(now_ms() < cron_at, "the Commit missed the cron's minute");
    let app = address(&daemon, "shop");
    let ok = first_answer(&app, "/") + OK - 1;
    for (path, status, times) in [
        ("/", 200, OK - 1),
        ("/missing", 404, MISSING),
        ("/broken", 503, BROKEN),
        ("/throw", 500, THROWN),
        ("/service", 200, SERVICE),
        ("/queue", 200, MESSAGES),
    ] {
        for _ in 0..times {
            visit(&app, path, status);
        }
    }
    // The longest any of them took, as seen from here.
    let longest = (0..WAITS)
        .map(|_| {
            let asked = Instant::now();
            visit(&app, "/wait", 200);
            asked.elapsed()
        })
        .max()
        .unwrap();

    let http = ok + MISSING + BROKEN + THROWN + SERVICE + MESSAGES + WAITS;
    // And the cron run.
    let everything = http + SERVICE + MESSAGES + 1;
    wait_until("every invocation", Duration::from_secs(90), || {
        (totals(&metrics(&daemon, "shop")).0 >= everything).then_some(())
    });
    thread::sleep(SETTLE);
    let body = metrics(&daemon, "shop");

    // (Worker, "trigger" or "status", name), and the errors by Worker.
    let mut counted = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut workers = BTreeSet::new();
    let mut slow = BTreeMap::<i64, u64>::new();
    let mut zero = 0;
    for (series, point) in points(&body) {
        let worker = series["worker"].as_str().unwrap();
        workers.insert(worker);
        let count = number(&point["count"]);
        for (kind, field) in [("trigger", "triggers"), ("status", "statuses")] {
            let named = point[field].as_object().unwrap();
            assert_eq!(named.values().map(number).sum::<u64>(), count, "{point}");
            for (name, value) in named {
                *counted.entry((worker, kind, name.as_str())).or_insert(0) += number(value);
            }
        }
        *errors.entry(worker).or_insert(0) += number(&point["errors"]);
        let buckets = point["duration"]["buckets"].as_array().unwrap();
        let empty = number(&point["duration"]["zero"]);
        let timed: u64 = buckets.iter().map(|bucket| number(&bucket[1])).sum();
        assert_eq!(empty + timed, count, "{point}");
        if worker == "shop" {
            zero += empty;
            for bucket in buckets {
                *slow.entry(bucket[0].as_i64().unwrap()).or_default() += number(&bucket[1]);
            }
        }
    }
    assert_eq!(workers, BTreeSet::from(["shop", "shop-api"]), "{body}");
    assert_eq!(
        counted,
        BTreeMap::from([
            (("shop", "trigger", "http"), http),
            (("shop", "status", "2xx"), ok + SERVICE + MESSAGES + WAITS),
            (("shop", "status", "4xx"), MISSING),
            (("shop", "status", "5xx"), BROKEN),
            // A Worker that threw answered no status of its own.
            (("shop", "status", "none"), THROWN),
            (("shop-api", "trigger", "service"), SERVICE),
            (("shop-api", "trigger", "queue"), MESSAGES),
            (("shop-api", "trigger", "cron"), 1),
            (("shop-api", "status", "2xx"), SERVICE),
            (("shop-api", "status", "none"), MESSAGES + 1),
        ]),
        "{body}"
    );
    assert_eq!(
        errors,
        BTreeMap::from([("shop", BROKEN + THROWN), ("shop-api", 0)]),
        "{body}"
    );
    assert_eq!(body["dropped"], json!({"batches": 0, "exporter": false}));

    // The median of the slowest `WAITS`, which are the requests that waited.
    // A bucket `i` holds (2^(i/8), 2^((i+1)/8)] us.
    let rank = http - WAITS / 2;
    let mut seen = zero;
    let (&bucket, _) = (slow.iter())
        .find(|&(_, &count)| {
            seen += count;
            seen >= rank
        })
        .expect("a percentile");
    let (low, high) = (
        (bucket as f64 / 8.0).exp2(),
        ((bucket + 1) as f64 / 8.0).exp2(),
    );
    assert!(high >= WAIT_US, "{high} us is less than the wait: {body}");
    let longest = longest.as_micros() as f64;
    assert!(
        low <= longest,
        "{low} us is more than the {longest} us measured outside: {body}"
    );
}

/// Asks for `/` again and again on one connection until `done`, so that a
/// busy App isn't bounded by the ports a host can give connections: how many
/// were answered, all of them 200.
fn flood(address: &str, done: &AtomicBool) -> u64 {
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut answered = 0;
    let mut line = String::new();
    while !done.load(Ordering::Relaxed) {
        writer
            .write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\n\r\n")
            .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line:?}");
        let mut length = None;
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0, "cut short");
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse::<usize>().ok();
            }
        }
        let mut body = vec![0; length.expect("a Content-Length")];
        reader.read_exact(&mut body).unwrap();
        answered += 1;
    }
    answered
}

#[test]
fn a_busy_app_leaves_anothers_counts_exact() {
    const QUIET: u32 = 40;
    const CONNECTIONS: usize = 4;
    const BUSY_FOR: Duration = Duration::from_secs(5);

    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let [busy, quiet] = ["busy", "quiet"].map(|name| {
        daemon.create_app(name);
        daemon.commit_artifact(name, greeter(name));
        address(&daemon, name)
    });
    let expected = first_answer(&quiet, "/") + u64::from(QUIET);
    first_answer(&busy, "/");

    let done = AtomicBool::new(false);
    let flooded = thread::scope(|scope| {
        let threads: Vec<_> = (0..CONNECTIONS)
            .map(|_| scope.spawn(|| flood(&busy, &done)))
            .collect();
        // The flood goes on for as long as these take.
        for _ in 0..QUIET {
            thread::sleep(BUSY_FOR / QUIET);
            visit(&quiet, "/", 200);
        }
        done.store(true, Ordering::Relaxed);
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .sum::<u64>()
    });
    assert!(flooded > 1_000, "only {flooded} requests made it busy");
    eprintln!("the busy App answered {flooded} requests");

    wait_counted(&daemon, "quiet", expected);
    thread::sleep(SETTLE);
    let body = metrics(&daemon, "quiet");
    assert_eq!(totals(&body), (expected, 0), "{body}");
    assert_eq!(body["dropped"], json!({"batches": 0, "exporter": false}));
}
