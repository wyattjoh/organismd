//! Where organismctl reaches organismd: its Unix socket, or its TCP API with
//! an API token.

use std::{ffi::OsString, fmt, path::PathBuf, time::Duration};

use anyhow::{Context as _, anyhow, bail};
use axum::body::Body;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::{Method, Request, StatusCode, header};
use reqwest::{Url, header::HeaderValue, redirect};
use tokio::time::Instant;

use crate::config::{self, API_TOKEN_ENV};

const URL_ENV: &str = "ORGANISM_URL";
const SOCKET_ENV: &str = "ORGANISM_SOCKET";
/// The longest that opening a connection takes, however long an answer may.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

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
            Err(_) => Err(Failure::Unanswered(anyhow!(
                "organismd sent nothing for {seconds} seconds"
            ))),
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
    pub async fn stream(&self, method: Method, path: &str) -> Result<Reply, Failure> {
        let idle = self.timeout;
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
}

/// A request to the TCP API, with the token.
fn api_request(
    client: &reqwest::Client,
    base: &str,
    authorization: &HeaderValue,
    method: &Method,
    path: &str,
) -> Result<reqwest::RequestBuilder, Failure> {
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
    Ok(client
        .request(method.clone(), format!("{base}{path}"))
        .header(header::AUTHORIZATION, authorization.clone()))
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
