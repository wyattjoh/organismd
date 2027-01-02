//! The loopback S3 endpoint every Instance's workerd keeps its cluster state
//! through ([ADR 0039](../../docs/adr/0039-loopback-storage-endpoint.md)).
//!
//! workerd renews its node's lease, lists its cluster's nodes and reads each
//! one's record every 3 s for as long as it runs, and a store such as R2 bills
//! each of those. Every write to an App's `v1/nodes/` passes through here, so
//! once they were listed, organismd answers those reads from what it saw
//! ([`Nodes`]). It renews a node's lease there too, while the Bucket lease
//! keeps every other organismd out for longer than an Instance serves on one.
//! Everything else goes to the store, signed with the App's own credentials,
//! its bodies streamed both ways.
//!
//! A request without an answer from the store gets a 503, which workerd
//! takes for a write that may have landed, as it does a lost connection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::serve::ListenerExt as _;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Limited};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::StorageAccess;
use super::minio::{SignedRequest, sign_unsigned_payload};
use crate::config::PortRange;
use crate::lease::until_lost;
use crate::token;

mod nodes;

use nodes::{Known, Nodes, Record, parse_listing, plain};

/// The most of a node's record, or of a listing of them, that is kept.
const KEPT: usize = 1024 * 1024;

/// workerd's lease, how long its record says it lasts.
const LEASE: Duration = Duration::from_secs(20);
/// How long an Instance serves after a renewal: peers' clocks may be 4 s ahead.
const SERVES: Duration = Duration::from_secs(16);

/// Headers that hold for one connection, or that the endpoint sets itself.
const DROPPED: &[HeaderName] = &[
    header::HOST,
    header::AUTHORIZATION,
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::TE,
    header::TRAILER,
    header::UPGRADE,
    header::EXPECT,
];
const SIGNING: &[&str] = &["x-amz-content-sha256", "x-amz-date", "x-amz-security-token"];

type HoldsLease = Arc<dyn Fn(Duration) -> bool + Send + Sync>;

pub struct Endpoint {
    address: SocketAddr,
    client: reqwest::Client,
    /// The store's `<scheme>://<host>[:<port>]`.
    origin: String,
    host: String,
    storage: StorageAccess,
    /// Cancelled once organismd no longer holds the Bucket lease.
    fence: CancellationToken,
    /// Whether it still does by the clock, which a daemon that was frozen past
    /// its lease learns before that token fires, and no other organismd can
    /// take it for the time given.
    holds_lease: HoldsLease,
    /// What each running Instance may reach, by its key's digest.
    instances: Mutex<HashMap<String, Arc<Scope>>>,
    /// What is known of each App's nodes. Past its last Instance only the
    /// leases granted to it are kept, until they end.
    nodes: Mutex<HashMap<String, Arc<Nodes>>>,
}

/// What one Instance may reach.
struct Scope {
    app: String,
    /// `/<bucket>/`.
    bucket: String,
    nodes: Arc<Nodes>,
}

/// An Instance's way in, closed when this is dropped.
pub struct Access {
    endpoint: Arc<Endpoint>,
    key: String,
    digest: String,
}

impl Access {
    /// The access key ID the Instance presents, and the secret itself: the
    /// endpoint checks nothing else, since only the Instance and organismd
    /// can read the file it is in.
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.endpoint.address)
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        let mut instances = self.endpoint.instances.lock().unwrap();
        let Some(scope) = instances.remove(&self.digest) else {
            return;
        };
        if instances.values().any(|other| other.app == scope.app) {
            return;
        }
        scope.nodes.forget();
        drop(scope);
        // A request under way still has its App's: it may be a write, which
        // the next Instance must hear of.
        (self.endpoint.nodes.lock().unwrap())
            .retain(|_, nodes| Arc::strong_count(nodes) > 1 || nodes.granted());
    }
}

impl Endpoint {
    /// Listens on a loopback port the kernel picks outside `apps` and
    /// `reserved`, whose ports the sandbox keeps Instances from or another
    /// listener needs.
    pub async fn start(
        storage: StorageAccess,
        apps: PortRange,
        reserved: &[u16],
        fence: CancellationToken,
        holds_lease: impl Fn(Duration) -> bool + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let (endpoint, region) = storage.storage_location();
        let origin = endpoint.map_or_else(
            || format!("https://s3.{region}.amazonaws.com"),
            |endpoint| endpoint.trim_end_matches('/').to_owned(),
        );
        let url = reqwest::Url::parse(&origin).context("parse the bucket endpoint")?;
        let host = url.host_str().context("the bucket endpoint has no host")?;
        let host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .context("configure the storage endpoint's client")?;
        let listener = listen(apps, reserved).await?;
        let endpoint = Arc::new(Self {
            address: listener.local_addr()?,
            client,
            origin,
            host,
            storage,
            fence,
            holds_lease: Arc::new(holds_lease),
            instances: Mutex::default(),
            nodes: Mutex::default(),
        });
        let router = Router::new().fallback(answer).with_state(endpoint.clone());
        let listener = listener.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        // For the life of the process: an Instance hands its objects off
        // through here as organismd stops.
        tokio::spawn(axum::serve(listener, router).into_future());
        Ok(endpoint)
    }

    /// The port every Instance's sandbox has to let it connect to.
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// Lets one Instance of `app` reach the App's Prefix in `bucket`.
    pub fn admit(self: &Arc<Self>, app: &str, bucket: &str) -> anyhow::Result<Access> {
        let key = token::hex(&token::random::<32>()?);
        let digest = token::sha256_hex(key.as_bytes());
        let mut instances = self.instances.lock().unwrap();
        // A Roll's two Instances see each other's writes. What is kept goes
        // with the App's last Instance, before organismd itself touches the
        // Prefix, to delete it or to convert it.
        let nodes = (self.nodes.lock().unwrap())
            .entry(app.to_owned())
            .or_default()
            .clone();
        if !instances.values().any(|scope| scope.app == app) {
            nodes.forget();
        }
        let scope = Scope {
            app: app.to_owned(),
            bucket: format!("/{bucket}/"),
            nodes,
        };
        instances.insert(digest.clone(), Arc::new(scope));
        Ok(Access {
            endpoint: self.clone(),
            key,
            digest,
        })
    }

    fn scope(&self, headers: &HeaderMap) -> Option<Arc<Scope>> {
        let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (_, credential) = authorization.split_once("Credential=")?;
        let (key, _) = credential.split_once('/')?;
        let digest = token::sha256_hex(key.as_bytes());
        self.instances.lock().unwrap().get(&digest).cloned()
    }

    async fn serve(&self, request: Request) -> Response {
        let Some(scope) = self.scope(request.headers()) else {
            return refusal(StatusCode::FORBIDDEN, "InvalidAccessKeyId");
        };
        let (parts, body) = request.into_parts();
        match scope.target(&parts) {
            Target::Outside => refusal(StatusCode::FORBIDDEN, "AccessDenied"),
            Target::Other => self.forward(&scope, &parts, body).await,
            Target::Nodes => self.list_nodes(&scope, &parts).await,
            Target::Node(name) if parts.method == Method::GET => {
                self.read_node(&scope, &parts, &name).await
            }
            Target::Node(name) => self.write_node(&scope, parts, body, &name).await,
        }
    }

    async fn list_nodes(&self, scope: &Scope, parts: &Parts) -> Response {
        let prefix = format!("{}/v1/nodes/", scope.app);
        if let Some(listing) = scope.nodes.listing(&prefix) {
            return ([(header::CONTENT_TYPE, "application/xml")], listing).into_response();
        }
        let changes = scope.nodes.changes();
        let (answer, body) = match self.fetch(scope, parts).await {
            Ok(fetched) => fetched,
            Err(answer) => return *answer,
        };
        if answer.status() == StatusCode::OK
            && let Some(listed) = parse_listing(&String::from_utf8_lossy(&body), &prefix)
        {
            scope.nodes.listed(changes, listed);
        }
        answer
    }

    async fn read_node(&self, scope: &Scope, parts: &Parts, name: &str) -> Response {
        match scope.nodes.read(name) {
            Some(Some((etag, body))) => return ([(header::ETAG, etag)], body).into_response(),
            Some(None) => return refusal(StatusCode::NOT_FOUND, "NoSuchKey"),
            None => {}
        }
        let changes = scope.nodes.changes();
        let (answer, body) = match self.fetch(scope, parts).await {
            Ok(fetched) => fetched,
            Err(answer) => return *answer,
        };
        if answer.status() != StatusCode::OK {
            return answer;
        }
        let (mut parts, _) = answer.into_parts();
        let body = scope.nodes.as_granted(name, body);
        // The store's may be of the record before the lease granted since.
        parts
            .headers
            .insert(header::CONTENT_LENGTH, body.len().into());
        if let Some(record) = Record::of(&parts.headers, body.clone()) {
            scope.nodes.found(changes, name, record);
        }
        Response::from_parts(parts, body.into())
    }

    async fn write_node(
        &self,
        scope: &Scope,
        mut parts: Parts,
        body: Body,
        name: &str,
    ) -> Response {
        // Nothing is written until the whole record arrived.
        let Ok(body) = Limited::new(body, KEPT).collect().await else {
            return refusal(StatusCode::BAD_REQUEST, "IncompleteBody");
        };
        let body = body.to_bytes();
        if parts.method == Method::PUT
            && let Some(version) = parts.headers.get(header::IF_MATCH)
            && (self.holds_lease)(SERVES)
            && scope.nodes.renew(name, version, &body)
        {
            return [(header::ETAG, version.clone())].into_response();
        }
        // Dropped with the request, should workerd give it up: whether it
        // landed is then unknown.
        let write = scope.nodes.write(name);
        // A renewal granted here left the store's version as it was, so an
        // older one sent again, or a drain, would still replace the record. It
        // must not shorten the lease.
        let body = scope.nodes.as_granted(name, body);
        if parts.method == Method::PUT {
            (parts.headers).insert(header::CONTENT_LENGTH, body.len().into());
        }
        let answer = self.forward(scope, &parts, body.clone().into()).await;
        match (&parts.method, answer.status()) {
            (&Method::PUT, StatusCode::OK) => {
                if let Some(record) = Record::of(answer.headers(), body) {
                    write.done(Known::Present(record));
                }
            }
            (&Method::DELETE, StatusCode::OK | StatusCode::NO_CONTENT) => {
                write.done(Known::Absent);
            }
            _ => {}
        }
        answer
    }

    /// The store's answer to a read, whole.
    async fn fetch(
        &self,
        scope: &Scope,
        parts: &Parts,
    ) -> Result<(Response, Bytes), Box<Response>> {
        let answer = self.forward(scope, parts, Bytes::new().into()).await;
        kept(answer).await
    }

    /// Sends a request on to the store with the App's credentials as they
    /// are now, so a rotation needs nothing of the Instance.
    async fn forward(&self, scope: &Scope, parts: &Parts, body: Body) -> Response {
        let Ok(credentials) = (self.storage.credentials())
            .get(&scope.app)
            .context("no credentials")
        else {
            return unanswered(&parts.method, "the App has no storage credentials");
        };
        let (path, query) = (parts.uri.path(), parts.uri.query().unwrap_or_default());
        let mut url = format!("{}{path}", self.origin);
        if !query.is_empty() {
            url = format!("{url}?{query}");
        }
        // A URL that reads as another path, as one with `..` does, would
        // leave the Prefix that was checked.
        let Some(url) = reqwest::Url::parse(&url)
            .ok()
            .filter(|url| url.path() == path && url.query().unwrap_or_default() == query)
        else {
            return refusal(StatusCode::BAD_REQUEST, "InvalidURI");
        };
        let mut headers = HeaderMap::new();
        let mut signed = Vec::new();
        for (name, value) in &parts.headers {
            if DROPPED.contains(name) || SIGNING.contains(&name.as_str()) {
                continue;
            }
            if name.as_str().starts_with("x-amz-") {
                let Ok(value) = value.to_str() else {
                    return refusal(StatusCode::BAD_REQUEST, "InvalidArgument");
                };
                signed.push((name.as_str().to_owned(), value.to_owned()));
            }
            headers.append(name.clone(), value.clone());
        }
        let (_, region) = self.storage.storage_location();
        let signature = sign_unsigned_payload(
            &SignedRequest {
                method: parts.method.as_str(),
                path,
                query,
                host: &self.host,
                body: b"",
                region,
                service: "s3",
                credentials: &credentials,
            },
            signed,
            SystemTime::now(),
        );
        for (name, value) in signature {
            let value = value.parse().expect("a signature is a header value");
            headers.insert(name, value);
        }
        let fenced = "organismd no longer holds the Bucket lease";
        let sent = (self.client.request(parts.method.clone(), url))
            .headers(headers)
            .body(reqwest::Body::wrap(Upload {
                body: Mutex::new(body),
                fence: self.fence.clone(),
                holds_lease: self.holds_lease.clone(),
            }))
            .send();
        let holds = || (self.holds_lease)(Duration::ZERO);
        let Some(answer) = until_lost(&self.fence, holds, sent).await else {
            return unanswered(&parts.method, fenced);
        };
        match answer {
            Ok(answer) => {
                let mut answer = axum::http::Response::<reqwest::Body>::from(answer).map(Body::new);
                for name in [header::CONNECTION, header::TRANSFER_ENCODING] {
                    answer.headers_mut().remove(name);
                }
                answer
            }
            Err(error) => unanswered(
                &parts.method,
                &format!("{:#}", anyhow::Error::from(error.without_url())),
            ),
        }
    }
}

/// Whether the endpoint may listen on `port`. The sandbox denies all of
/// `apps`, the ports past its last whole block too.
fn free(port: u16, apps: PortRange, reserved: &[u16]) -> bool {
    !apps.contains(port) && !reserved.contains(&port)
}

async fn listen(apps: PortRange, reserved: &[u16]) -> anyhow::Result<TcpListener> {
    // Held until one fits, so the kernel doesn't offer a port twice.
    let mut refused = Vec::new();
    for _ in 0..64 {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .context("listen for the Instances' storage requests")?;
        if free(listener.local_addr()?.port(), apps, reserved) {
            return Ok(listener);
        }
        refused.push(listener);
    }
    anyhow::bail!(
        "every port the kernel offers for the storage endpoint is in portRange or reserved"
    )
}

async fn answer(State(endpoint): State<Arc<Endpoint>>, request: Request) -> Response {
    endpoint.serve(request).await
}

/// What a request names.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// The listing of the App's node records.
    Nodes,
    /// One node record, read or written whole.
    Node(String),
    /// Anything else of the App's.
    Other,
    /// Not the App's.
    Outside,
}

impl Scope {
    fn target(&self, parts: &Parts) -> Target {
        let (path, query) = (parts.uri.path(), parts.uri.query().unwrap_or_default());
        let Some(key) = path.strip_prefix(&self.bucket) else {
            return Target::Outside;
        };
        if key.is_empty() {
            return self.listing(&parts.method, query);
        }
        let Some(key) = key.strip_prefix(&format!("{}/", self.app)) else {
            return Target::Outside;
        };
        // A store may read `%2f` as a slash, and a copy reads another key;
        // workerd sends neither here.
        let decoded = percent_encoding::percent_decode_str(key).decode_utf8_lossy();
        if decoded.split('/').any(|part| part == "." || part == "..")
            || parts.headers.contains_key("x-amz-copy-source")
        {
            return Target::Outside;
        }
        let whole = query.is_empty() && !parts.headers.contains_key(header::RANGE);
        match key.strip_prefix("v1/nodes/") {
            Some(name)
                if whole
                    && plain(name)
                    && [Method::GET, Method::PUT, Method::DELETE].contains(&parts.method) =>
            {
                Target::Node(name.to_owned())
            }
            // workerd writes its records whole; a write in parts would go
            // unseen.
            Some(_) if ![Method::GET, Method::HEAD].contains(&parts.method) => Target::Outside,
            _ => Target::Other,
        }
    }

    /// A bucket-level request: only a listing below the App's Prefix.
    fn listing(&self, method: &Method, query: &str) -> Target {
        let pairs: Vec<_> = (query.split('&'))
            .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
            .collect();
        let mut prefixes = pairs.iter().filter(|(name, _)| *name == "prefix");
        let (Some((_, prefix)), None) = (prefixes.next(), prefixes.next()) else {
            return Target::Outside;
        };
        let prefix = percent_encoding::percent_decode_str(prefix).decode_utf8_lossy();
        let Some(below) = prefix.strip_prefix(&format!("{}/", self.app)) else {
            return Target::Outside;
        };
        if method != Method::GET || !pairs.contains(&("list-type", "2")) {
            return Target::Outside;
        }
        match below {
            "v1/nodes/" if pairs.len() == 2 => Target::Nodes,
            _ => Target::Other,
        }
    }
}

/// An answer with its body read, or as it is when that is too long or cut
/// short.
async fn kept(answer: Response) -> Result<(Response, Bytes), Box<Response>> {
    let (parts, body) = answer.into_parts();
    match Limited::new(body, KEPT).collect().await {
        Ok(body) => {
            let body = body.to_bytes();
            Ok((Response::from_parts(parts, body.clone().into()), body))
        }
        Err(error) => Err(Box::new(unanswered(&Method::GET, &error.to_string()))),
    }
}

fn refusal(status: StatusCode, code: &str) -> Response {
    let body =
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code></Error>");
    (status, [(header::CONTENT_TYPE, "application/xml")], body).into_response()
}

fn unanswered(method: &Method, error: &str) -> Response {
    eprintln!("organismd: an Instance's storage {method} got no answer: {error}");
    refusal(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable")
}

/// A request's body as reqwest takes one, its length kept. A task of the
/// client's own reads it, whatever becomes of the request, so it breaks off by
/// itself once organismd no longer holds the Bucket lease.
struct Upload {
    /// Never locked: reqwest wants a body it could share, and polls it alone.
    body: Mutex<Body>,
    fence: CancellationToken,
    holds_lease: HoldsLease,
}

impl hyper::body::Body for Upload {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        if self.fence.is_cancelled() || !(self.holds_lease)(Duration::ZERO) {
            let error = std::io::Error::other("organismd no longer holds the Bucket lease");
            return Poll::Ready(Some(Err(axum::Error::new(error))));
        }
        Pin::new(self.body.get_mut().unwrap()).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.lock().unwrap().is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.lock().unwrap().size_hint()
    }
}

#[cfg(test)]
mod tests;
