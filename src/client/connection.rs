//! Where organismctl reaches organismd: its Unix socket, or its TCP API with
//! an API token.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, ready};
use std::{ffi::OsString, fmt, io, path::PathBuf, time::Duration};

use anyhow::{Context as _, anyhow, bail};
use axum::body::Body;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::{Method, Request, StatusCode, header};
use reqwest::{Url, header::HeaderValue, redirect};
use rustls_platform_verifier::ConfigVerifierExt as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::config::{self, API_TOKEN_ENV};

const URL_ENV: &str = "ORGANISM_URL";
const SOCKET_ENV: &str = "ORGANISM_SOCKET";
/// The longest that opening a connection takes, however long an answer may.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long one address of a host has to answer before the next is tried too.
const NEXT_ADDRESS: Duration = Duration::from_millis(300);

/// What decides where organismd is. It has no `Debug`, as it holds the token.
pub struct Inputs {
    /// `--socket`.
    pub flag: Option<PathBuf>,
    pub url: Option<OsString>,
    pub token: Option<OsString>,
    pub socket: Option<OsString>,
    pub default_socket: PathBuf,
}

impl Inputs {
    pub fn from_env(flag: Option<PathBuf>) -> Self {
        Self {
            flag,
            url: std::env::var_os(URL_ENV),
            token: std::env::var_os(API_TOKEN_ENV),
            socket: std::env::var_os(SOCKET_ENV),
            default_socket: config::default_socket(),
        }
    }
}

pub struct Connection {
    target: Target,
    timeout: Duration,
}

enum Target {
    Socket(PathBuf),
    Api {
        base: String,
        authorization: HeaderValue,
        client: reqwest::Client,
    },
}

/// A request organismd gave no answer to. No request is sent twice.
#[derive(Debug)]
pub enum Failure {
    /// Nothing was sent, so organismd did nothing.
    NotSent(anyhow::Error),
    /// The request may have reached organismd, but no complete answer came
    /// back, so it may have been acted on.
    Unanswered(anyhow::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (Self::NotSent(error) | Self::Unanswered(error)) = self;
        write!(f, "{error:#}")
    }
}

impl std::error::Error for Failure {}

impl Failure {
    /// Whether organismd fell silent on a connection that may still be open, so that what it sent
    /// last may not have arrived.
    pub fn is_silence(&self) -> bool {
        matches!(self, Self::Unanswered(error) if error.is::<Silence>())
    }
}

/// For how many seconds organismd sent nothing.
#[derive(Debug)]
struct Silence(u64);

impl fmt::Display for Silence {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "organismd sent nothing for {} seconds", self.0)
    }
}

impl std::error::Error for Silence {}

/// An answer whose body is read as it comes.
pub struct Reply {
    pub status: StatusCode,
    body: Body,
    idle: Duration,
}

impl Reply {
    /// The body's next bytes, or `None` after a body that ended properly.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Failure> {
        let seconds = self.idle.as_secs();
        let next = async {
            loop {
                let Some(frame) = self.body.frame().await.transpose()? else {
                    return Ok(None);
                };
                if let Ok(bytes) = frame.into_data() {
                    return Ok(Some(bytes));
                }
            }
        };
        match tokio::time::timeout(self.idle, next).await {
            Ok(next) => next.map_err(|error: axum::Error| {
                let error = anyhow::Error::new(error);
                Failure::Unanswered(error.context("the connection ended before the answer did"))
            }),
            Err(_) => Err(Failure::Unanswered(Silence(seconds).into())),
        }
    }
}

/// An explicit `--socket`, then `ORGANISM_URL`, then `ORGANISM_SOCKET`, then
/// the default socket. An empty variable is unset.
pub fn resolve(inputs: Inputs, timeout: Duration) -> anyhow::Result<Connection> {
    let set = |value: Option<OsString>| value.filter(|value| !value.is_empty());
    let socket = |path| {
        Ok(Connection {
            target: Target::Socket(path),
            timeout,
        })
    };
    if let Some(path) = inputs.flag {
        return socket(path);
    }
    let variable = set(inputs.socket);
    let Some(url) = set(inputs.url) else {
        return socket(variable.map_or(inputs.default_socket, PathBuf::from));
    };
    if variable.is_some() {
        bail!("{URL_ENV} and {SOCKET_ENV} are both set; unset one, or pass --socket");
    }
    let base = base_url(url)?;
    let Some(token) = set(inputs.token) else {
        bail!("{URL_ENV} needs an API token in {API_TOKEN_ENV}");
    };
    let mut authorization = token
        .to_str()
        .and_then(|token| HeaderValue::from_str(&format!("Bearer {token}")).ok())
        .with_context(|| format!("{API_TOKEN_ENV} holds characters an HTTP header can't carry"))?;
    authorization.set_sensitive(true);
    // The token goes to the URL's host alone: no redirect, and no proxy.
    let client = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        // Shorter than the request's deadline, so a connection that never
        // opens is reported as nothing sent.
        .connect_timeout(timeout.mul_f32(0.9).min(CONNECT_TIMEOUT))
        .build()
        .context("set up the HTTP client")?;
    Ok(Connection {
        target: Target::Api {
            base,
            authorization,
            client,
        },
        timeout,
    })
}

/// The URL that API paths follow. No error repeats it, since it may hold a
/// credential.
fn base_url(url: OsString) -> anyhow::Result<String> {
    let url = url
        .to_str()
        .and_then(|url| Url::parse(url).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .with_context(|| format!("{URL_ENV} must be an http or https URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("{URL_ENV} must not hold a user name or password; set {API_TOKEN_ENV} instead");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("{URL_ENV} must not hold a query or fragment");
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The target, as shown to the operator.
impl fmt::Display for Connection {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.target {
            Target::Socket(path) => write!(f, "socket {}", path.display()),
            Target::Api { base, .. } => f.write_str(base),
        }
    }
}

impl Connection {
    /// Sends one request, once, and answers whatever status organismd gave
    /// and its body. `path` is an API path with each segment percent-encoded,
    /// and `body` is JSON.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes), Failure> {
        let seconds = self.timeout.as_secs();
        let timed_out = || anyhow!("{method} {path} timed out after {seconds} seconds");
        match &self.target {
            Target::Socket(socket) => {
                // Not a deadline `Instant`, which a huge --timeout-seconds overflows.
                let started = Instant::now();
                let stream = tokio::time::timeout(self.timeout, super::connect(socket))
                    .await
                    .map_err(|_| Failure::NotSent(timed_out()))?
                    .map_err(Failure::NotSent)?;
                let answer = crate::http::request(stream, method.clone(), "organismd", path, body);
                let left = self.timeout.saturating_sub(started.elapsed());
                tokio::time::timeout(left, answer)
                    .await
                    .map_err(|_| Failure::Unanswered(timed_out()))?
                    .map_err(Failure::Unanswered)
            }
            Target::Api {
                base,
                authorization,
                client,
            } => {
                let mut request =
                    api_request(client, base, authorization, &method, path)?.timeout(self.timeout);
                if let Some(body) = body {
                    request = request
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body);
                }
                let failed = |error| api_failure(error, base, timed_out());
                let response = request.send().await.map_err(failed)?;
                let status = response.status();
                Ok((status, response.bytes().await.map_err(failed)?))
            }
        }
    }

    /// Like [`Connection::request`], but returns at the answer's head. The
    /// timeout bounds the wait for that and for each chunk, not the whole.
    /// It starts again whenever some of `body`, which comes with its exact
    /// length, was sent. An answer before all of it was sent is read too.
    pub async fn stream(
        &self,
        method: Method,
        path: &str,
        body: Option<(Body, u64)>,
    ) -> Result<Reply, Failure> {
        let idle = self.timeout;
        if let Some((body, length)) = body {
            let (status, body) = self.upload(method, path, body, length).await?;
            return Ok(Reply { status, body, idle });
        }
        let seconds = idle.as_secs();
        let timed_out = || anyhow!("{method} {path} timed out after {seconds} seconds");
        let (status, body) = match &self.target {
            Target::Socket(socket) => {
                let stream = tokio::time::timeout(idle, super::connect(socket))
                    .await
                    .map_err(|_| Failure::NotSent(timed_out()))?
                    .map_err(Failure::NotSent)?;
                let request = Request::builder()
                    .method(method.clone())
                    .uri(path)
                    .header(header::HOST, "organismd")
                    .body(Body::empty())
                    .map_err(|error| Failure::NotSent(error.into()))?;
                let answer = crate::http::send_request(stream, request);
                let response = tokio::time::timeout(idle, answer)
                    .await
                    .map_err(|_| Failure::Unanswered(timed_out()))?
                    .map_err(Failure::Unanswered)?;
                (response.status(), Body::new(response.into_body()))
            }
            Target::Api {
                base,
                authorization,
                client,
            } => {
                let request = api_request(client, base, authorization, &method, path)?;
                let response = tokio::time::timeout(idle, request.send())
                    .await
                    .map_err(|_| Failure::Unanswered(timed_out()))?
                    .map_err(|error| api_failure(error, base, timed_out()))?;
                let status = response.status();
                (status, Body::new(reqwest::Body::from(response)))
            }
        };
        Ok(Reply { status, body, idle })
    }

    /// Not through reqwest, which reports a failed write rather than the
    /// answer that came before it.
    async fn upload(
        &self,
        method: Method,
        path: &str,
        body: Body,
        length: u64,
    ) -> Result<(StatusCode, Body), Failure> {
        let idle = self.timeout;
        let seconds = idle.as_secs();
        let timed_out = anyhow!("{method} {path} timed out after {seconds} seconds");
        let request = Request::builder()
            .method(method)
            .header(header::CONTENT_LENGTH, length);
        let invalid = |error: hyper::http::Error| Failure::NotSent(error.into());
        match &self.target {
            Target::Socket(socket) => {
                let request = request
                    .uri(path)
                    .header(header::HOST, "organismd")
                    .body(body)
                    .map_err(invalid)?;
                match tokio::time::timeout(idle, super::connect(socket)).await {
                    Ok(stream) => {
                        let stream = stream.map_err(Failure::NotSent)?;
                        exchange(stream, request, idle, timed_out).await
                    }
                    Err(_) => Err(Failure::NotSent(timed_out)),
                }
            }
            Target::Api {
                base,
                authorization,
                ..
            } => {
                check_path(path)?;
                let url = Url::parse(base).expect("checked by `base_url`");
                let host = url.host_str().expect("checked by `base_url`");
                let authority = match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_string(),
                };
                let request = request
                    .uri(format!("{}{path}", url.path().trim_end_matches('/')))
                    .header(header::HOST, authority)
                    .header(header::AUTHORIZATION, authorization.clone())
                    .body(body)
                    .map_err(invalid)?;
                let unopened = |error: anyhow::Error| {
                    Failure::NotSent(error.context(format!("connect to organismd at {base}")))
                };
                let host = host.trim_start_matches('[').trim_end_matches(']');
                let port = url.port_or_known_default().expect("http or https");
                let opened = async {
                    let stream = connect(host, port).await?;
                    if url.scheme() == "http" {
                        return Ok(Stream::Left(stream));
                    }
                    let name = ServerName::try_from(host.to_string())?;
                    let config = ClientConfig::with_platform_verifier()?;
                    let tls = TlsConnector::from(Arc::new(config));
                    Ok(Stream::Right(tls.connect(name, stream).await?))
                };
                match tokio::time::timeout(idle, opened).await {
                    Ok(stream) => {
                        exchange(stream.map_err(unopened)?, request, idle, timed_out).await
                    }
                    Err(_) => Err(unopened(timed_out)),
                }
            }
        }
    }
}

type Stream = tokio_util::either::Either<TcpStream, tokio_rustls::client::TlsStream<TcpStream>>;

/// Connects to whichever address of `host` answers first, each tried a little
/// after the one before.
async fn connect(host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let addresses = tokio::net::lookup_host((host, port)).await?;
    let attempts: Vec<_> = (0..)
        .zip(addresses)
        .map(|(before, address)| {
            Box::pin(async move {
                tokio::time::sleep(NEXT_ADDRESS * before).await;
                TcpStream::connect(address).await
            })
        })
        .collect();
    if attempts.is_empty() {
        bail!("{host} has no address");
    }
    let (stream, _) = futures::future::select_ok(attempts).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Sends `request` over `stream` and answers at the answer's head, or fails
/// with `timed_out` once nothing was sent for `idle`.
async fn exchange<S>(
    stream: S,
    request: Request<Body>,
    idle: Duration,
    timed_out: anyhow::Error,
) -> Result<(StatusCode, Body), Failure>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let sent = Arc::new(Mutex::new(Instant::now()));
    let stream = Sending {
        stream,
        sent: sent.clone(),
        cut: false,
    };
    let answer = crate::http::send_request(stream, request);
    tokio::pin!(answer);
    loop {
        let left = idle.saturating_sub(sent.lock().unwrap().elapsed());
        if let Ok(answer) = tokio::time::timeout(left, &mut answer).await {
            let answer = answer.map_err(Failure::Unanswered)?;
            return Ok((answer.status(), Body::new(answer.into_body())));
        }
        if sent.lock().unwrap().elapsed() >= idle {
            return Err(Failure::Unanswered(timed_out));
        }
    }
}

/// A connection that a large body is sent over. A peer may answer and close it
/// while the body is still on its way, and hyper would give up at the write
/// that fails, without reading that answer. So such a write never ends here,
/// and the reads say how the connection did.
struct Sending<S> {
    stream: S,
    /// When bytes were last sent.
    sent: Arc<Mutex<Instant>>,
    cut: bool,
}

impl<S: AsyncRead + Unpin> AsyncRead for Sending<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Sending<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.cut {
            return Poll::Pending;
        }
        // hyper reads before it writes, so the end of the connection wakes it.
        let Ok(written) = ready!(Pin::new(&mut self.stream).poll_write(cx, bytes)) else {
            self.cut = true;
            return Poll::Pending;
        };
        *self.sent.lock().unwrap() = Instant::now();
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if self.cut {
            return Poll::Pending;
        }
        if ready!(Pin::new(&mut self.stream).poll_flush(cx)).is_err() {
            self.cut = true;
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if self.cut {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// A request to the TCP API, with the token.
fn api_request(
    client: &reqwest::Client,
    base: &str,
    authorization: &HeaderValue,
    method: &Method,
    path: &str,
) -> Result<reqwest::RequestBuilder, Failure> {
    check_path(path)?;
    Ok(client
        .request(method.clone(), format!("{base}{path}"))
        .header(header::AUTHORIZATION, authorization.clone()))
}

fn check_path(path: &str) -> Result<(), Failure> {
    // A URL drops these segments, which would name another route.
    let dots = |segment: &str| {
        ["%2e", "%2e%2e"]
            .iter()
            .any(|dots| segment.eq_ignore_ascii_case(dots))
    };
    if path.split(['/', '?']).any(dots) {
        let error = anyhow!("a URL can't carry the name . or .. in {path}");
        return Err(Failure::NotSent(error));
    }
    Ok(())
}

fn api_failure(error: reqwest::Error, base: &str, timed_out: anyhow::Error) -> Failure {
    let sent = !(error.is_connect() || error.is_builder());
    let timeout = error.is_timeout();
    let mut error = anyhow::Error::new(error);
    if timeout {
        error = error.context(timed_out);
    }
    if sent {
        Failure::Unanswered(error)
    } else {
        Failure::NotSent(error.context(format!("connect to organismd at {base}")))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;
    use tokio::net::TcpListener;

    use super::*;

    fn to(url: String, timeout: Duration) -> Connection {
        let inputs = Inputs {
            flag: None,
            url: Some(url.into()),
            token: Some("token".into()),
            socket: None,
            default_socket: PathBuf::new(),
        };
        resolve(inputs, timeout).unwrap()
    }

    async fn get(connection: &Connection) -> Failure {
        let request = connection.request(Method::GET, "/status", None);
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .unwrap()
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_failure_says_whether_the_request_was_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Reads the request, then hangs up without an answer.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
        });
        let lost = get(&to(url.clone(), Duration::from_secs(5))).await;
        assert!(matches!(lost, Failure::Unanswered(_)), "{lost}");
        server.await.unwrap();
        // Nothing listens there any more.
        let refused = get(&to(url, Duration::from_secs(5))).await;
        assert!(matches!(refused, Failure::NotSent(_)), "{refused}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let late = get(&to(url, Duration::from_millis(500))).await;
        assert!(matches!(late, Failure::Unanswered(_)), "{late}");
        assert!(late.to_string().contains("timed out"), "{late}");

        let socket = Inputs {
            flag: Some("/nonexistent/organismd.sock".into()),
            url: None,
            token: None,
            socket: None,
            default_socket: PathBuf::new(),
        };
        let connection = resolve(socket, Duration::from_secs(5)).unwrap();
        let missing = get(&connection).await;
        assert!(matches!(missing, Failure::NotSent(_)), "{missing}");

        // A URL would read this as another route.
        let dots = to("http://127.0.0.1:1".into(), Duration::from_secs(5));
        let request = dots.request(Method::GET, "/apps/shop/d1/%2E%2E/query", None);
        let refused = request.await.unwrap_err().to_string();
        assert!(refused.contains("can't carry"), "{refused}");
    }
}
