//! One-shot HTTP/1.1 requests over an already connected stream, used for the
//! daemon's Unix socket and for celld's internal operator listener.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderMap, HeaderName};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};

pub async fn request<S>(
    stream: S,
    method: Method,
    authority: &str,
    path: &str,
    body: Option<Bytes>,
) -> anyhow::Result<(StatusCode, Bytes)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (status, _, body) = request_with(stream, method, authority, path, &[], body).await?;
    Ok((status, body))
}

/// Like [`request`], but sends `headers` too and answers with the
/// response's headers.
pub async fn request_with<S>(
    stream: S,
    method: Method,
    authority: &str,
    path: &str,
    headers: &[(HeaderName, String)],
    body: Option<Bytes>,
) -> anyhow::Result<(StatusCode, HeaderMap, Bytes)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let response = send_with(stream, method, authority, path, headers, body).await?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await?.to_bytes();
    Ok((status, headers, body))
}

/// Like [`request`], but hands back the response as soon as its head
/// arrives, so a streamed body can be read as it comes.
pub async fn send<S>(
    stream: S,
    method: Method,
    authority: &str,
    path: &str,
    body: Option<Bytes>,
) -> anyhow::Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    send_with(stream, method, authority, path, &[], body).await
}

async fn send_with<S>(
    stream: S,
    method: Method,
    authority: &str,
    path: &str,
    headers: &[(HeaderName, String)],
    body: Option<Bytes>,
) -> anyhow::Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, authority);
    if body.is_some() {
        builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
    }
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let request = builder.body(Full::new(body.unwrap_or_default()))?;
    Ok(sender.send_request(request).await?)
}
