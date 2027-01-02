use std::collections::VecDeque;

use axum::http::Uri;

use super::*;
use crate::config::{Config, Credentials};
use crate::storage::AppCredentials;

type Answer = (u16, &'static str, String);
type Asked = (Method, Uri, HeaderMap, Bytes);

/// A store that answers from a script, and what it was asked.
#[derive(Clone, Default)]
struct Store {
    answers: Arc<Mutex<VecDeque<Answer>>>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Store {
    fn then(&self, status: u16, etag: &'static str, body: &str) {
        let answer = (status, etag, body.to_owned());
        self.answers.lock().unwrap().push_back(answer);
    }

    fn asked(&self) -> Vec<String> {
        (self.asked.lock().unwrap().iter())
            .map(|(method, uri, ..)| format!("{method} {uri}"))
            .collect()
    }

    async fn answer(State(store): State<Store>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let asked = (parts.method, parts.uri, parts.headers, body);
        store.asked.lock().unwrap().push(asked);
        let next = store.answers.lock().unwrap().pop_front();
        match next {
            Some((status, etag, body)) => (
                StatusCode::from_u16(status).unwrap(),
                [(header::ETAG, etag)],
                body,
            )
                .into_response(),
            // A request the script doesn't answer hangs.
            None => std::future::pending().await,
        }
    }
}

struct Fixture {
    store: Store,
    endpoint: Arc<Endpoint>,
    fence: CancellationToken,
    /// For how long no other organismd can take the bucket, in seconds; none
    /// once this one lost it.
    held: Arc<Mutex<Option<u64>>>,
}

const NODES: &str = "/bucket?list-type=2&prefix=shop%2Fv1%2Fnodes%2F";

impl Fixture {
    async fn start() -> Self {
        let store = Store::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .fallback(Store::answer)
            .with_state(store.clone());
        tokio::spawn(axum::serve(listener, router).into_future());
        let mut config =
            Config::parse(r#"{"bucket":"bucket","budget":{"memoryMb":2048}}"#).unwrap();
        config.endpoint = Some(url);
        config.region = "auto".into();
        let credentials = Credentials {
            access_key_id: "stored-id".into(),
            secret_access_key: "stored-secret".into(),
            session_token: None,
        };
        let credentials = Arc::new(AppCredentials::new(&config, &credentials, None).unwrap());
        credentials.ensure("shop", 1).await.unwrap();
        let fence = CancellationToken::new();
        let held = Arc::new(Mutex::new(Some(20)));
        let storage = StorageAccess::new(&config, credentials);
        let endpoint = Endpoint::start(storage, config.port_range, &[], fence.clone(), {
            let held = held.clone();
            move |time: Duration| {
                held.lock()
                    .unwrap()
                    .is_some_and(|held| time.as_secs() <= held)
            }
        })
        .await
        .unwrap();
        Self {
            store,
            endpoint,
            fence,
            held,
        }
    }

    fn admit(&self) -> Access {
        self.endpoint.admit("shop", "bucket").unwrap()
    }
}

async fn ask(access: &Access, method: Method, target: &str, body: &str) -> (u16, String) {
    ask_if(access, method, target, body, "\"earlier\"").await
}

async fn ask_if(
    access: &Access,
    method: Method,
    target: &str,
    body: &str,
    version: &str,
) -> (u16, String) {
    let target = target.replacen("/bucket?", "/bucket/?", 1);
    let answer = reqwest::Client::new()
        .request(method, format!("{}{target}", access.url()))
        .header(
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/20270101/auto/s3/aws4_request, SignedHeaders=host, Signature=0",
                access.key()
            ),
        )
        .header("if-match", version)
        .header("x-amz-meta-own", "kept")
        .body(body.to_owned())
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap();
    (answer.status().as_u16(), answer.text().await.unwrap())
}

fn listing(records: &[(&str, &str)]) -> String {
    let contents: String = (records.iter())
        .map(|(name, etag)| {
            format!("<Contents><Key>shop/v1/nodes/{name}</Key><LastModified>2027-01-01T00:00:00.000Z</LastModified><ETag>&quot;{etag}&quot;</ETag><Size>3</Size></Contents>")
        })
        .collect();
    format!("<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>")
}

#[tokio::test]
async fn a_request_reaches_the_store_signed_as_the_app() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    fixture
        .store
        .then(412, "", "<Error><Code>PreconditionFailed</Code></Error>");
    let answer = ask(
        &access,
        Method::PUT,
        "/bucket/shop/v1/cells/a%20b?x=1",
        "body",
    )
    .await;
    assert_eq!(
        answer,
        (412, "<Error><Code>PreconditionFailed</Code></Error>".into())
    );
    assert_eq!(
        fixture.store.asked(),
        ["PUT /bucket/shop/v1/cells/a%20b?x=1"]
    );
    let asked = fixture.store.asked.lock().unwrap();
    let (_, _, headers, body) = &asked[0];
    assert_eq!(body, "body");
    assert_eq!(headers["if-match"], "\"earlier\"");
    assert_eq!(headers["content-length"], "4");
    let authorization = headers["authorization"].to_str().unwrap();
    assert!(
        authorization.contains("Credential=stored-id/"),
        "{authorization}"
    );
    assert!(
        authorization
            .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-meta-own,"),
        "{authorization}"
    );
}

#[tokio::test]
async fn an_instance_reaches_only_its_apps_prefix_and_only_while_it_runs() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    for (method, target) in [
        (Method::GET, "/bucket/other/v1/nodes/a.json"),
        (Method::GET, "/bucket/shop"),
        (Method::GET, "/bucket/shop_/a"),
        (Method::GET, "/elsewhere/shop/a"),
        (Method::GET, "/bucket?list-type=2"),
        (Method::GET, "/bucket?list-type=2&prefix=other%2F"),
        (
            Method::GET,
            "/bucket?list-type=2&prefix=shop%2F&prefix=other%2F",
        ),
        (Method::POST, "/bucket?delete=&prefix=shop%2F"),
        (Method::GET, "/bucket/shop/..%2Fother/a"),
        (Method::GET, "/bucket/shop/%2e%2e%2Fother/a"),
        // Parts of a node record would go unseen.
        (Method::POST, "/bucket/shop/v1/nodes/a.json?uploads="),
    ] {
        let (status, _) = ask(&access, method, target, "").await;
        assert_eq!(status, 403, "{target}");
    }
    let (url, key) = (access.url(), access.key().to_owned());
    let copy = reqwest::Client::new()
        .put(format!("{url}/bucket/shop/a"))
        .header(
            "authorization",
            format!("AWS4-HMAC-SHA256 Credential={key}/x"),
        )
        .header("x-amz-copy-source", "/bucket/other/a")
        .send()
        .await
        .unwrap();
    assert_eq!(copy.status(), 403);
    drop(access);
    let answer = reqwest::Client::new()
        .get(format!("{url}/bucket/shop/a"))
        .header(
            "authorization",
            format!("AWS4-HMAC-SHA256 Credential={key}/x"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 403);
    assert!(fixture.store.asked().is_empty());
}

#[tokio::test]
async fn nodes_are_listed_once_and_then_followed_through_their_writes() {
    let fixture = Fixture::start().await;
    // A Roll's two Instances.
    let (old, new) = (fixture.admit(), fixture.admit());
    let store = &fixture.store;
    store.then(200, "", &listing(&[("a.json", "1")]));
    assert!(
        ask(&old, Method::GET, NODES, "")
            .await
            .1
            .contains("nodes/a.json<")
    );
    store.then(200, "\"1\"", "one");
    let a = "/bucket/shop/v1/nodes/a.json";
    let b = "/bucket/shop/v1/nodes/b.json";
    assert_eq!(ask(&old, Method::GET, a, "").await, (200, "one".into()));
    assert_eq!(store.asked().len(), 2);
    // From here on, only the writes reach the store.
    store.then(200, "\"2\"", "");
    assert_eq!(ask(&old, Method::PUT, a, "two").await.0, 200);
    store.then(200, "\"3\"", "");
    assert_eq!(ask(&new, Method::PUT, b, "new").await.0, 200);
    for access in [&old, &new] {
        let (_, listed) = ask(access, Method::GET, NODES, "").await;
        assert!(
            listed.contains("<Key>shop/v1/nodes/a.json</Key>"),
            "{listed}"
        );
        assert!(listed.contains("<ETag>&quot;2&quot;</ETag>"), "{listed}");
        assert!(
            listed.contains("<Key>shop/v1/nodes/b.json</Key>"),
            "{listed}"
        );
        assert_eq!(ask(access, Method::GET, a, "").await, (200, "two".into()));
        assert_eq!(ask(access, Method::GET, b, "").await, (200, "new".into()));
    }
    store.then(204, "", "");
    assert_eq!(ask(&new, Method::DELETE, a, "").await.0, 204);
    assert!(!ask(&new, Method::GET, NODES, "").await.1.contains("a.json"));
    assert_eq!(ask(&new, Method::GET, a, "").await.0, 404);
    assert_eq!(store.asked().len(), 5, "{:?}", store.asked());
}

#[tokio::test]
async fn after_a_write_that_may_have_landed_the_store_is_asked_again() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    let store = &fixture.store;
    let a = "/bucket/shop/v1/nodes/a.json";
    for refused in [412, 500] {
        store.then(200, "", &listing(&[("a.json", "1")]));
        ask(&access, Method::GET, NODES, "").await;
        store.then(refused, "", "");
        assert_eq!(ask(&access, Method::PUT, a, "two").await.0, refused);
        store.then(200, "", &listing(&[("a.json", "9")]));
        let (_, listed) = ask(&access, Method::GET, NODES, "").await;
        assert!(listed.contains("&quot;9&quot;"), "{listed}");
        store.then(200, "\"9\"", "nine");
        assert_eq!(ask(&access, Method::GET, a, "").await, (200, "nine".into()));
        // Forget what was kept, for the next round.
        store.then(500, "", "");
        ask(&access, Method::DELETE, a, "").await;
    }
}

#[tokio::test]
async fn a_write_the_instance_gave_up_leaves_its_record_unknown() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    let store = &fixture.store;
    store.then(200, "", &listing(&[]));
    ask(&access, Method::GET, NODES, "").await;
    let gone = reqwest::Client::new()
        .put(format!("{}/bucket/shop/v1/nodes/a.json", access.url()))
        .header(
            "authorization",
            format!("AWS4-HMAC-SHA256 Credential={}/x", access.key()),
        )
        .body("one")
        .timeout(Duration::from_millis(300))
        .send()
        .await;
    assert!(gone.unwrap_err().is_timeout());
    store.then(200, "", &listing(&[("a.json", "1")]));
    let (_, listed) = ask(&access, Method::GET, NODES, "").await;
    assert!(listed.contains("a.json"), "{listed}");
}

#[tokio::test]
async fn nothing_reaches_the_store_once_the_bucket_lease_is_lost() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    let a = "/bucket/shop/v1/nodes/a.json";
    let held = ask(&access, Method::PUT, a, "held");
    let lose = async {
        while fixture.store.asked().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fixture.fence.cancel();
    };
    let ((status, _), ()) = tokio::join!(held, lose);
    assert_eq!(status, 503);
    assert_eq!(ask(&access, Method::PUT, a, "late").await.0, 503);
    assert_eq!(fixture.store.asked().len(), 1);
}

#[tokio::test]
async fn a_daemon_frozen_past_its_lease_forwards_nothing_as_it_wakes() {
    let fixture = Fixture::start().await;
    let access = fixture.admit();
    // The fence fires only once its watcher runs.
    *fixture.held.lock().unwrap() = None;
    let late = ask(&access, Method::PUT, "/bucket/shop/v1/cells/a", "late").await;
    assert_eq!(late.0, 503);
    assert!(fixture.store.asked().is_empty());
}

#[test]
fn a_listing_that_is_not_whole_is_not_kept() {
    let whole = listing(&[("a.json", "1")]);
    assert_eq!(parse_listing(&whole, "shop/v1/nodes/").unwrap().len(), 1);
    for cut in [
        whole.replace("false", "true"),
        whole.replace("shop/v1", "other/v1"),
        whole.replace("a.json", "a&amp;b"),
        "<Error><Code>SlowDown</Code></Error>".into(),
    ] {
        assert!(parse_listing(&cut, "shop/v1/nodes/").is_none(), "{cut}");
    }
}

const NODE: &str = "/bucket/shop/v1/nodes/a.json";

/// A node's record that runs out `seconds` from now.
fn node(write: u64, seconds: i64, more: serde_json::Value) -> String {
    let mut record = serde_json::json!({
        "node": "a", "address": "127.0.0.1:1", "instance": 7, "draining": false,
        "expires_ms": crate::lease::now_ms().saturating_add_signed(seconds * 1000), "write": write,
    });
    for (key, value) in more.as_object().unwrap() {
        record[key] = value.clone();
    }
    record.to_string()
}

fn expiry(record: &str) -> u64 {
    let record: serde_json::Value = serde_json::from_str(record).unwrap();
    record["expires_ms"].as_u64().unwrap()
}

/// An Instance whose record the store holds as version 1, running out `seconds`
/// from now.
async fn joined(fixture: &Fixture, seconds: i64) -> Access {
    let access = fixture.admit();
    fixture.store.then(200, "\"1\"", "");
    let first = node(1, seconds, serde_json::json!({}));
    assert_eq!(ask(&access, Method::PUT, NODE, &first).await.0, 200);
    access
}

#[tokio::test]
async fn a_renewal_that_changes_nothing_else_never_reaches_the_store() {
    let fixture = Fixture::start().await;
    let access = joined(&fixture, 10).await;
    for write in 2..5 {
        let renewal = node(write, 10 + write as i64, serde_json::json!({}));
        let answer = ask_if(&access, Method::PUT, NODE, &renewal, "\"1\"").await;
        assert_eq!(answer.0, 200);
        assert_eq!(ask(&access, Method::GET, NODE, "").await, (200, renewal));
    }
    assert_eq!(fixture.store.asked().len(), 1);
}

#[tokio::test]
async fn any_other_write_of_a_record_reaches_the_store() {
    use serde_json::json;
    let renewal = |more| node(9, 15, more);
    for (body, version) in [
        (renewal(json!({"draining": true})), "\"1\""),
        (renewal(json!({"expires_ms": 0, "draining": true})), "\"1\""),
        (renewal(json!({"namespaces": ["new"]})), "\"1\""),
        (renewal(json!({"instance": 8})), "\"1\""),
        // Not the version there is.
        (renewal(json!({})), "\"0\""),
        // Longer than the lease organismd allows for.
        (node(9, 60, json!({})), "\"1\""),
        // No later than the one before.
        (node(9, 5, json!({})), "\"1\""),
        ("no record".into(), "\"1\""),
    ] {
        let fixture = Fixture::start().await;
        let access = joined(&fixture, 10).await;
        fixture.store.then(412, "", "");
        let answer = ask_if(&access, Method::PUT, NODE, &body, version).await;
        assert_eq!(answer.0, 412, "{body}");
    }
}

#[tokio::test]
async fn a_renewal_reaches_the_store_while_another_organismd_could_take_the_bucket_first() {
    let fixture = Fixture::start().await;
    let access = joined(&fixture, 10).await;
    *fixture.held.lock().unwrap() = Some(15);
    fixture.store.then(200, "\"2\"", "");
    let renewal = node(2, 15, serde_json::json!({}));
    assert_eq!(
        ask_if(&access, Method::PUT, NODE, &renewal, "\"1\"")
            .await
            .0,
        200
    );
    assert_eq!(fixture.store.asked().len(), 2);
}

#[tokio::test]
async fn a_lease_granted_here_outlives_what_the_store_says_of_it() {
    let fixture = Fixture::start().await;
    let old = joined(&fixture, -300).await;
    let store = &fixture.store;
    let in_store = node(1, -300, serde_json::json!({}));
    let renewal = node(2, 15, serde_json::json!({}));
    assert_eq!(
        ask_if(&old, Method::PUT, NODE, &renewal, "\"1\"").await.0,
        200
    );
    // A write that may have landed: a peer must not take the node for dead.
    store.then(500, "", "");
    let draining = node(3, 16, serde_json::json!({"draining": true}));
    ask_if(&old, Method::PUT, NODE, &draining, "\"1\"").await;
    store.then(200, "\"1\"", &in_store);
    let (_, read) = ask(&old, Method::GET, NODE, "").await;
    assert_eq!(expiry(&read), expiry(&renewal));
    // Nor must the App's next Instance, should this one's end be unsure.
    drop(old);
    let new = fixture.admit();
    store.then(200, "\"1\"", &in_store);
    let (_, read) = ask(&new, Method::GET, NODE, "").await;
    assert_eq!(expiry(&read), expiry(&renewal));
    // One that gave its lease up has none.
    store.then(200, "", &listing(&[("a.json", "4")]));
    ask(&new, Method::GET, NODES, "").await;
    let left = node(4, 0, serde_json::json!({"expires_ms": 0, "draining": true}));
    store.then(200, "\"4\"", &left);
    assert_eq!(ask(&new, Method::GET, NODE, "").await.1, left);
}

#[test]
fn a_write_that_outlives_its_instance_leaves_the_next_ones_records_alone() {
    let nodes = Nodes::default();
    let late = nodes.write("a.json");
    nodes.forget();
    let listed = parse_listing(&listing(&[("a.json", "1")]), "shop/v1/nodes/").unwrap();
    nodes.listed(nodes.changes(), listed);
    let headers = HeaderMap::from_iter([(header::ETAG, "\"1\"".parse().unwrap())]);
    let before = Record::of(&headers, "before".into()).unwrap();
    nodes.found(nodes.changes(), "a.json", before);
    assert!(nodes.listing("shop/v1/nodes/").is_some());
    assert!(nodes.read("a.json").unwrap().is_some());
    drop(late);
    // It may have landed since that listing and that read.
    assert!(nodes.listing("shop/v1/nodes/").is_none());
    assert!(nodes.read("a.json").is_none());
    drop(nodes.write("a.json"));
}

#[tokio::test]
async fn an_older_renewal_sent_again_never_shortens_the_lease() {
    use serde_json::json;
    // A retry of the last renewal, an older one, a drain and a release.
    for (write, seconds, more) in [
        (3, 15, json!({})),
        (2, 12, json!({})),
        (4, 12, json!({"draining": true})),
        (4, 0, json!({"expires_ms": 0, "draining": true})),
    ] {
        let fixture = Fixture::start().await;
        let access = joined(&fixture, 10).await;
        let latest = node(3, 15, json!({}));
        for renewal in [&node(2, 12, json!({})), &latest] {
            let answer = ask_if(&access, Method::PUT, NODE, renewal, "\"1\"").await;
            assert_eq!(answer.0, 200);
        }
        assert_eq!(fixture.store.asked().len(), 1);
        fixture.store.then(200, "\"2\"", "");
        let sent = match write {
            3 => latest.clone(),
            _ => node(write, seconds, more),
        };
        assert_eq!(
            ask_if(&access, Method::PUT, NODE, &sent, "\"1\"").await.0,
            200
        );
        let stored = {
            let asked = fixture.store.asked.lock().unwrap();
            let (_, _, headers, body) = asked.last().unwrap();
            assert_eq!(headers["content-length"], body.len().to_string());
            String::from_utf8(body.to_vec()).unwrap()
        };
        let released = seconds == 0;
        let end = if released { 0 } else { expiry(&latest) };
        assert_eq!(expiry(&stored), end, "{sent}");
        assert_eq!(stored.contains("\"draining\":true"), write == 4);
        // What a peer reads.
        assert_eq!(ask(&access, Method::GET, NODE, "").await.1, stored);
    }
}

#[tokio::test]
async fn an_apps_last_instance_leaves_only_the_leases_granted_to_it() {
    let fixture = Fixture::start().await;
    let kept = || fixture.endpoint.nodes.lock().unwrap().len();
    let (first, second) = (joined(&fixture, 10).await, fixture.admit());
    drop(first);
    assert!(ask(&second, Method::GET, NODE, "").await.1.contains("node"));
    drop(second);
    assert_eq!(kept(), 0);
    let access = joined(&fixture, 10).await;
    let renewal = node(2, 15, serde_json::json!({}));
    ask_if(&access, Method::PUT, NODE, &renewal, "\"1\"").await;
    let nodes = access.endpoint.nodes.lock().unwrap()["shop"].clone();
    drop(access);
    assert_eq!(kept(), 1);
    assert!(nodes.read("a.json").is_none() && nodes.granted());
}

#[test]
fn the_endpoint_listens_on_no_port_the_sandbox_denies_or_another_listener_needs() {
    // The last two ports make no whole block.
    let (first, last) = (20000, 20009);
    let apps = PortRange { first, last };
    for (port, fits) in [(19999, true), (20000, false), (20009, false), (20010, true)] {
        assert_eq!(free(port, apps, &[6188]), fits, "{port}");
    }
    assert!(!free(6188, apps, &[6188]));
}

/// Records as the next reads of the store find them: `a.json`, version 1.
fn stored(body: &str) -> Record {
    let headers = HeaderMap::from_iter([(header::ETAG, "\"1\"".parse().unwrap())]);
    Record::of(&headers, body.to_owned().into()).unwrap()
}

/// What is known once an Instance listed its peers and read `a.json`.
fn read_once(nodes: &Nodes, body: &str) {
    let listed = parse_listing(&listing(&[("a.json", "1")]), "shop/v1/nodes/").unwrap();
    nodes.listed(nodes.changes(), listed);
    nodes.found(nodes.changes(), "a.json", stored(body));
}

fn renewed(nodes: &Nodes, body: &str) -> bool {
    let version = "\"1\"".parse().unwrap();
    nodes.renew("a.json", &version, &body.to_owned().into())
}

#[test]
fn a_read_that_a_renewal_overtook_is_not_kept() {
    let more = serde_json::json!({});
    let (old, new) = (node(1, 5, more.clone()), node(2, 15, more));
    let nodes = Nodes::default();
    let listed = parse_listing(&listing(&[("a.json", "1")]), "shop/v1/nodes/").unwrap();
    nodes.listed(nodes.changes(), listed);
    // Two Instances of a Roll read it at once.
    let (first, second) = (nodes.changes(), nodes.changes());
    let late = nodes.as_granted("a.json", old.clone().into());
    nodes.found(second, "a.json", stored(&old));
    assert!(renewed(&nodes, &new));
    nodes.found(first, "a.json", stored(std::str::from_utf8(&late).unwrap()));
    assert_eq!(nodes.read("a.json").unwrap().unwrap().1, new);
}

#[test]
fn a_write_that_outlives_its_instance_takes_no_lease_granted_since() {
    let more = serde_json::json!({});
    let (old, new) = (node(1, 5, more.clone()), node(2, 15, more));
    for outcome in [Known::Present(stored(&old)), Known::Absent, Known::Unknown] {
        let nodes = Nodes::default();
        let late = nodes.write("a.json");
        nodes.forget();
        read_once(&nodes, &old);
        assert!(renewed(&nodes, &new));
        late.done(outcome);
        // The store is asked again, and its answer lasts as long as granted.
        assert!(nodes.read("a.json").is_none());
        let read = nodes.as_granted("a.json", old.clone().into());
        assert_eq!(expiry(std::str::from_utf8(&read).unwrap()), expiry(&new));
        // A lease given up stays so.
        let left = node(3, 0, serde_json::json!({"expires_ms": 0, "draining": true}));
        assert_eq!(nodes.as_granted("a.json", left.clone().into()), left);
    }
}

#[tokio::test]
async fn an_upload_goes_no_further_once_the_lease_ran_out_though_nothing_fired() {
    let fixture = Fixture::start().await;
    for lost in [false, true] {
        *fixture.held.lock().unwrap() = Some(20);
        let (frames, body) = futures::channel::mpsc::unbounded::<Result<Bytes, std::io::Error>>();
        let (read, mut was_read) = futures::channel::mpsc::unbounded();
        let body = futures::StreamExt::inspect(body, move |_| {
            let _ = read.unbounded_send(());
        });
        let upload = Upload {
            body: Mutex::new(Body::from_stream(body)),
            fence: fixture.fence.clone(),
            holds_lease: fixture.endpoint.holds_lease.clone(),
        };
        // Nothing but the client itself looks at the lease here.
        let sent = tokio::spawn(
            (reqwest::Client::new().put(&fixture.endpoint.origin))
                .body(reqwest::Body::wrap(upload))
                .send(),
        );
        frames.unbounded_send(Ok("half".into())).unwrap();
        futures::StreamExt::next(&mut was_read).await.unwrap();
        // The client waits for the rest as the host is suspended.
        tokio::time::sleep(Duration::from_millis(50)).await;
        if lost {
            *fixture.held.lock().unwrap() = None;
        } else {
            fixture.store.then(200, "", "");
        }
        frames.unbounded_send(Ok("rest".into())).unwrap();
        drop(frames);
        let answer = tokio::time::timeout(Duration::from_secs(5), sent);
        assert_eq!(answer.await.unwrap().unwrap().is_err(), lost);
        // The store took the first whole, and nothing of the second.
        let asked = fixture.store.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].3, "halfrest");
    }
}
