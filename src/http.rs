//! One-shot HTTP/1.1 requests over an already connected stream, used for the
//! daemon's Unix socket and for workerd's private Operator socket.

use axum::body::Body;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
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

/// Like [`request`], but reads at most `limit` bytes of the response's body,
/// for a peer that must not decide how much memory the answer takes. A larger
/// body comes back as `None`, and the connection is dropped.
pub async fn request_limited<S>(
    stream: S,
    method: Method,
    authority: &str,
    path: &str,
    body: Option<Bytes>,
    limit: usize,
) -> anyhow::Result<(StatusCode, Option<Bytes>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let response = send_with(stream, method, authority, path, &[], body).await?;
    let status = response.status();
    match Limited::new(response.into_body(), limit).collect().await {
        Ok(body) => Ok((status, Some(body.to_bytes()))),
        Err(error) if error.is::<LengthLimitError>() => Ok((status, None)),
        Err(error) => Err(anyhow::anyhow!(error)),
    }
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

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    /// Reads `response` from a peer that then holds the connection open.
    async fn limited(response: &'static str, limit: usize) -> Option<Bytes> {
        let (client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let mut request = [0; 1024];
            assert!(server.read(&mut request).await.unwrap() > 0);
            server.write_all(response.as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        });
        let reply = request_limited(client, Method::GET, "peer", "/", None, limit);
        let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), reply)
            .await
            .expect("an answer")
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        body
    }

    #[tokio::test]
    async fn a_body_of_the_limit_is_read_and_one_byte_more_is_not() {
        let response = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nrows";
        assert_eq!(limited(response, 4).await.as_deref(), Some(&b"rows"[..]));
        assert_eq!(limited(response, 3).await, None);
    }

    #[tokio::test]
    async fn an_endless_body_is_given_up_at_the_limit() {
        let response = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n4\r\nrows\r\n";
        assert_eq!(limited(response, 3).await, None);
    }
}
