//! Ingress: the Organism's plain-HTTP front door. It routes each request by
//! exact Host match to one of the claiming App's healthy Nodes, taking turns
//! among them, and keeps every Node's health fresh from celld's own health
//! endpoint.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{StatusCode, Version};
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

use crate::supervisor::{Route, Supervisor};

const HEALTH_INTERVAL: Duration = Duration::from_secs(1);
/// How many Nodes a request may try to connect to. A Node can stop between
/// being picked and being reached; nothing was sent to it yet, so the next
/// one can take the request.
const CONNECT_ATTEMPTS: usize = 3;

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
    let mut attempt = 1;
    let stream = loop {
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
        match TcpStream::connect(node).await {
            Ok(stream) => break stream,
            Err(_) if attempt < CONNECT_ATTEMPTS => attempt += 1,
            Err(error) => {
                return plain(
                    StatusCode::BAD_GATEWAY,
                    format!("the Node for Host {host} failed: {error}"),
                );
            }
        }
    };
    match forward(stream, &host, request).await {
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

async fn forward(stream: TcpStream, host: &str, mut request: Request) -> anyhow::Result<Response> {
    strip_hop_by_hop(request.headers_mut());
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
    tokio::spawn(connection);
    let mut response = sender.send_request(request).await?;
    strip_hop_by_hop(response.headers_mut());
    Ok(response.map(Body::new))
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
}
