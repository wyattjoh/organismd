//! Ingress: the Organism's plain-HTTP front door. It routes each request by
//! exact Host match to one of the claiming App's healthy Nodes, taking turns
//! among them, and keeps every Node's health fresh from celld's own health
//! endpoint.
//!
//! An HTTP/1.1 `GET` asking to upgrade to `websocket` keeps its upgrade
//! headers on the way to the Node; when the Node answers 101, Ingress hands
//! the client the 101 and splices the two connections both ways until either
//! side closes. Ingress never speaks the WebSocket protocol itself: a Node
//! that stops (a drain, a replacement, a crash) ends its sockets as celld
//! does, with a 1012 Close when it sends one and otherwise by closing the
//! connection. Each splice also belongs to the Node it was routed to and
//! ends when that Node stops: celld's drain waits for its sockets, and a
//! preserving one (a single-Node replacement, a delete, a daemon stop) never
//! closes them itself, so Ingress closes the connection (the client sees
//! 1006) instead of letting the drain wait out its deadline. A handing-off
//! Node first gets a moment to send its own 1012 Close. Either way a client
//! reconnects to a healthy Node. An upgrade request must carry no body: one
//! with a nonzero `Content-Length` or a `Transfer-Encoding` gets a 400 and
//! its connection is closed, since its body framing would otherwise be
//! left outstanding on a switched connection. Any other `Upgrade` is
//! declined: the request reaches the Node as an ordinary one without its
//! upgrade headers, as a server that ignores the header would answer it.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, HttpBody as _};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{StatusCode, Version};
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::supervisor::{Route, Supervisor};

const HEALTH_INTERVAL: Duration = Duration::from_secs(1);
/// How many Nodes a request may try to connect to. A Node can stop between
/// being picked and being reached; nothing was sent to it yet, so the next
/// one can take the request.
const CONNECT_ATTEMPTS: usize = 3;
/// How long a spliced WebSocket keeps carrying the other direction once one
/// side has closed its own, so a close frame still in flight reaches its
/// peer without a client that never closes holding the splice open.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Headers that describe one connection rather than the request, so they
/// never cross the proxy (RFC 9110 section 7.6.1).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub fn router(supervisor: Arc<Supervisor>) -> Router {
    Router::new().fallback(proxy).with_state(supervisor)
}

/// Checks every running Node's health once per interval, for as long as the
/// returned task runs.
pub fn spawn_health_checks(supervisor: Arc<Supervisor>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(HEALTH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let nodes = supervisor.nodes();
            futures::future::join_all(nodes.iter().map(|node| node.check_health())).await;
        }
    })
}

async fn proxy(State(supervisor): State<Arc<Supervisor>>, request: Request) -> Response {
    let Some(host) = host(&request) else {
        return plain(
            StatusCode::BAD_REQUEST,
            "the request has no Host".to_string(),
        );
    };
    let upgrade = is_websocket_upgrade(&request);
    if upgrade && !request.body().is_end_stream() {
        let mut response = plain(
            StatusCode::BAD_REQUEST,
            "a WebSocket upgrade request must not carry a body".to_string(),
        );
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        return response;
    }
    let mut attempt = 1;
    let (stream, node) = loop {
        let node = match supervisor.route(&host) {
            Route::Unknown => {
                return plain(StatusCode::NOT_FOUND, format!("no App claims Host {host}"));
            }
            Route::Unavailable(app) => {
                let mut response = plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("App {app} has no healthy Node"),
                );
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return response;
            }
            Route::Node(node) => node,
        };
        match TcpStream::connect(node.public).await {
            Ok(stream) => break (stream, node),
            Err(_) if attempt < CONNECT_ATTEMPTS => attempt += 1,
            Err(error) => {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    format!("the Node for Host {host} failed: {error}"),
                );
            }
        }
    };
    let upgrade = upgrade.then(|| node.websockets());
    match forward(stream, &host, request, upgrade).await {
        Ok(response) => response,
        Err(error) => plain(
            StatusCode::BAD_GATEWAY,
            format!("the Node for Host {host} failed: {error:#}"),
        ),
    }
}

/// The request's Host, lowercased, from its Host header or else from an
/// absolute-form target.
fn host(request: &Request) -> Option<String> {
    let host = match request.headers().get(header::HOST) {
        Some(value) => value.to_str().ok()?,
        None => request.uri().authority()?.as_str(),
    };
    Some(host.to_ascii_lowercase())
}

/// Sends the request to the Node on `stream`. `upgrade`, given for a
/// WebSocket upgrade, is the Node's token whose cancellation ends the splice.
async fn forward(
    stream: TcpStream,
    host: &str,
    mut request: Request,
    upgrade: Option<CancellationToken>,
) -> anyhow::Result<Response> {
    let client_upgrade = upgrade.map(|stopped| (hyper::upgrade::on(&mut request), stopped));
    strip_hop_by_hop(request.headers_mut());
    if client_upgrade.is_some() {
        set_websocket_upgrade(request.headers_mut());
    }
    if !request.headers().contains_key(header::HOST) {
        request
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_str(host)?);
    }
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |target| target.as_str())
        .parse()?;
    *request.uri_mut() = target;
    *request.version_mut() = Version::HTTP_11;

    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(stream)).await?;
    tokio::spawn(connection.with_upgrades());
    let mut response = sender.send_request(request).await?;
    let upgrades = match client_upgrade {
        Some((client, stopped)) if response.status() == StatusCode::SWITCHING_PROTOCOLS => {
            Some((client, hyper::upgrade::on(&mut response), stopped))
        }
        _ => None,
    };
    strip_hop_by_hop(response.headers_mut());
    let Some((client, node, stopped)) = upgrades else {
        return Ok(response.map(Body::new));
    };
    set_websocket_upgrade(response.headers_mut());
    tokio::spawn(async move {
        let spliced = async {
            let Ok((client, node)) = tokio::try_join!(client, node) else {
                return;
            };
            splice(TokioIo::new(client), TokioIo::new(node)).await;
        };
        // Dropping the splice closes both connections.
        tokio::select! {
            () = spliced => {}
            () = stopped.cancelled() => {}
        }
    });
    Ok(response.map(|_| Body::empty()))
}

/// Whether the request opens a WebSocket (RFC 6455 section 4.1): an HTTP/1.1
/// `GET` whose `Connection` names `upgrade` and whose `Upgrade` names
/// `websocket`.
fn is_websocket_upgrade(request: &Request) -> bool {
    request.method() == axum::http::Method::GET
        && request.version() == Version::HTTP_11
        && has_token(request.headers(), header::CONNECTION, "upgrade")
        && has_token(request.headers(), header::UPGRADE, "websocket")
}

fn has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(token))
}

fn set_websocket_upgrade(headers: &mut HeaderMap) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
}

/// Copies bytes both ways between an upgraded client and Node connection.
/// Once either side stops sending, the other side's write half is shut and
/// the remaining direction gets `CLOSE_GRACE` to finish before both drop.
async fn splice<C, N>(client: C, node: N)
where
    C: AsyncRead + AsyncWrite,
    N: AsyncRead + AsyncWrite,
{
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut node_read, mut node_write) = tokio::io::split(node);
    let upstream = async {
        let _ = tokio::io::copy(&mut client_read, &mut node_write).await;
        let _ = node_write.shutdown().await;
    };
    let downstream = async {
        let _ = tokio::io::copy(&mut node_read, &mut client_write).await;
        let _ = client_write.shutdown().await;
    };
    tokio::pin!(upstream, downstream);
    tokio::select! {
        () = &mut upstream => {
            let _ = tokio::time::timeout(CLOSE_GRACE, downstream).await;
        }
        () = &mut downstream => {
            let _ = tokio::time::timeout(CLOSE_GRACE, upstream).await;
        }
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
}

fn plain(status: StatusCode, message: String) -> Response {
    (status, format!("{message}\n")).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_hop_by_hop_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("close, x-trace"),
        );
        headers.insert("x-trace", HeaderValue::from_static("1"));
        headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        strip_hop_by_hop(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key(header::CONTENT_TYPE));
    }

    fn request(method: &str, connection: &str, upgrade: &str) -> Request {
        Request::builder()
            .method(method)
            .header(header::CONNECTION, connection)
            .header(header::UPGRADE, upgrade)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn recognizes_only_websocket_upgrades() {
        assert!(is_websocket_upgrade(&request(
            "GET",
            "Upgrade",
            "websocket"
        )));
        assert!(is_websocket_upgrade(&request(
            "GET",
            "keep-alive, Upgrade",
            "WebSocket"
        )));
        assert!(!is_websocket_upgrade(&request(
            "POST",
            "upgrade",
            "websocket"
        )));
        assert!(!is_websocket_upgrade(&request(
            "GET",
            "keep-alive",
            "websocket"
        )));
        assert!(!is_websocket_upgrade(&request("GET", "upgrade", "h2c")));
    }

    #[tokio::test]
    async fn a_splice_carries_both_ways_and_ends_when_one_side_closes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, client_end) = tokio::io::duplex(64);
        let (mut node, node_end) = tokio::io::duplex(64);
        let spliced = tokio::spawn(splice(client_end, node_end));
        client.write_all(b"ping").await.unwrap();
        let mut buffer = [0; 4];
        node.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"ping");
        node.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"pong");

        // The Node goes away; the client sees the end of the stream, and the
        // splice finishes although the client never closes.
        drop(node);
        assert_eq!(client.read(&mut buffer).await.unwrap(), 0);
        tokio::time::timeout(CLOSE_GRACE * 2, spliced)
            .await
            .expect("the splice ends")
            .unwrap();
    }
}
