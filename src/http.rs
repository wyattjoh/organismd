//! One-shot HTTP/1.1 requests over an already connected stream, used for the
//! daemon's Unix socket and for celld's internal operator listener.

use axum::body::Body;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderMap, HeaderName};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};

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
    send_request(stream, builder.body(Full::new(body.unwrap_or_default()))?).await
}

/// Send one request and return as soon as the response head arrives.
pub async fn send_request<S, B>(
    stream: S,
    request: Request<B>,
) -> anyhow::Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    Ok(sender.send_request(request).await?)
}

/// Read files in bounded chunks on demand.
pub fn reader_body(reader: impl AsyncRead + Unpin + Send + 'static) -> Body {
    Body::from_stream(futures::stream::try_unfold(
        reader,
        |mut reader| async move {
            let mut bytes = bytes::BytesMut::with_capacity(64 * 1024);
            if reader.read_buf(&mut bytes).await? == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            Ok(Some((bytes.freeze(), reader)))
        },
    ))
}
