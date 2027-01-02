use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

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
    held: Arc<AtomicBool>,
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
        let held = Arc::new(AtomicBool::new(true));
        let storage = StorageAccess::new(&config, credentials);
        let endpoint = Endpoint::start(storage, config.port_range, fence.clone(), {
            let held = held.clone();
            move || held.load(Ordering::SeqCst)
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
        .header("if-match", "\"earlier\"")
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
        // Parts of a node record would go unseen.
        (Method::POST, "/bucket/shop/v1/nodes/a.json?uploads="),
    ] {
        let (status, _) = ask(&access, method, target, "").await;
        assert_eq!(status, 403, "{target}");
    }
    let (url, key) = (access.url(), access.key().to_owned());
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
    fixture.held.store(false, Ordering::SeqCst);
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
