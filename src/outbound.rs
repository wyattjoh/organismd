//! The Outbound filter (ADR 0035): a process of its own for each App, which
//! workerd hands every outbound call of the App's Workers and which makes the
//! permitted ones.
//!
//! workerd speaks to it as to an HTTP forward proxy, over a private Unix
//! socket: `fetch` sends a request line with the whole URL, whose scheme alone
//! tells https from http, and `connect()` sends a `CONNECT`. The filter
//! resolves the name, checks every address ([`Policy`]) and dials the address
//! it checked, so no second lookup can change it. A tailnet destination the
//! App declares is called by the App's own machine instead ([`tailnet`]), and
//! every other one refused. It verifies TLS itself. A redirect is the Worker's
//! to follow, and comes back as a new request.
//!
//! organismd starts it, writes it its [`Policy`] on standard input, one JSON
//! line each time it changes, and reads what it reports on standard output,
//! one byte each: [`READY`] once it listens and again once it goes by a changed
//! policy, and a [`Reason`] for each refusal. It never logs where a call went
//! or what it carried.

pub(crate) mod policy;
mod tailnet;

use std::net::IpAddr;
use std::os::fd::{AsRawFd as _, RawFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use bytes::Bytes;
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::upgrade::Upgraded;
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::TokioIo;
use rustls_platform_verifier::ConfigVerifierExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_util::either::Either as Stream;

use policy::{Call, Policy, Reason, Target};

/// What the filter reports once it listens by the first policy, and once for
/// each later one it has taken up.
pub(crate) const READY: u8 = b'+';

/// The header that tells a Worker the filter refused its call, and why. It is
/// taken off every other response, so no server can pretend to it.
const REFUSED_HEADER: HeaderName = HeaderName::from_static("organism-outbound-refused");

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// For each address tried, and again for the TLS handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a tailnet connection may stay silent before a second is tried
/// beside it: a few in a thousand never get an answer.
const SECOND_ATTEMPT: Duration = Duration::from_secs(1);
/// How long after a response began its connection may serve another request.
const REUSE: Duration = Duration::from_secs(5);
/// How often a tunnel whose caller sent its last byte checks for its leaving.
const HANG_UP_POLL: Duration = Duration::from_secs(1);
/// hyper's own limit, 100, is lower than what workerd took by itself.
const MAX_HEADERS: usize = 1024;
/// Threads for the calls. An App's filter moves bytes and little more.
const WORKER_THREADS: usize = 2;

type Body = Either<Incoming, Full<Bytes>>;
/// What a connection leads to.
#[derive(Clone, Copy)]
enum Dialed {
    /// The filter connected to it itself.
    Public(std::net::SocketAddr),
    /// The App's machine did, on the tailnet.
    Tailnet(IpAddr),
}

/// A connection the filter made itself, or the App's machine did.
struct Connection {
    dialed: Dialed,
    /// The name its certificate must have.
    name: String,
    stream: Stream<TcpStream, TokioIo<Upgraded>>,
}

/// Runs the filter until organismd closes its standard input.
pub fn main(socket: &Path) -> ExitCode {
    let served = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .enable_all()
        .build()
        .context("start the runtime")
        .and_then(|runtime| {
            let served = runtime.block_on(serve(socket));
            // A read of standard input or a lookup may still block a thread.
            runtime.shutdown_background();
            served
        });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("outbound filter: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(socket: &Path) -> anyhow::Result<()> {
    let mut policies = BufReader::new(tokio::io::stdin()).lines();
    let Some(first) = policies.next_line().await.context("read the policy")? else {
        return Ok(());
    };
    // A host without CA certificates still makes plain calls.
    let tls = ClientConfig::with_platform_verifier()
        .map(|mut config| {
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            TlsConnector::from(Arc::new(config))
        })
        .inspect_err(|error| eprintln!("outbound filter: every https call will fail: {error}"))
        .ok();
    let filter = Arc::new(Filter {
        policy: RwLock::new(serde_json::from_str(&first).context("decode the policy")?),
        tls,
        refusals: Default::default(),
        taken_up: AtomicU64::new(1),
        news: Notify::new(),
    });
    let listener =
        UnixListener::bind(socket).with_context(|| format!("listen on {}", socket.display()))?;
    let accepting = async {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(answer_connection(filter.clone(), stream));
                }
                Err(error) => {
                    // Out of descriptors, most likely: some may come free.
                    eprintln!("outbound filter: accept a call: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    };
    let updating = async {
        while let Some(line) = policies.next_line().await.context("read the policy")? {
            let policy = serde_json::from_str(&line).context("decode the policy")?;
            *filter.policy.write().unwrap() = policy;
            filter.taken_up.fetch_add(1, Ordering::Relaxed);
            filter.news.notify_one();
        }
        anyhow::Ok(())
    };
    tokio::select! {
        () = accepting => Ok(()),
        updated = updating => updated,
        reported = filter.report() => reported.context("report to organismd"),
    }
}

/// Answers the calls workerd makes on one connection.
async fn answer_connection(filter: Arc<Filter>, stream: UnixStream) {
    let kept = Arc::new(Mutex::new(None));
    let service = hyper::service::service_fn(move |request| {
        let (filter, kept) = (filter.clone(), kept.clone());
        async move { filter.answer(request, &kept).await }
    });
    // An error is a caller that left, or a call that failed and so closes the
    // connection, which the Worker sees as a failed fetch.
    let _ = hyper::server::conn::http1::Builder::new()
        .preserve_header_case(true)
        .max_headers(MAX_HEADERS)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

struct Filter {
    policy: RwLock<Policy>,
    /// `None` when the host has no CA certificate to verify with.
    tls: Option<TlsConnector>,
    /// The refusals not yet reported, by [`Reason`].
    refusals: [AtomicU64; Reason::ALL.len()],
    /// The policies taken up and not yet reported.
    taken_up: AtomicU64,
    news: Notify,
}

/// Why a call wasn't made.
#[derive(Debug)]
enum Failure {
    Refused(Reason),
    /// The destination didn't answer, or didn't prove who it is.
    Unreached,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason.message()),
            Self::Unreached => f.write_str("the destination could not be reached"),
        }
    }
}

impl std::error::Error for Failure {}

/// Where a `fetch` goes.
#[derive(Clone, PartialEq, Eq)]
struct Origin {
    tls: bool,
    /// Without an IPv6 address's brackets.
    host: String,
    port: u16,
}

impl Origin {
    fn of(uri: &Uri) -> Option<Self> {
        let (tls, default_port) = match uri.scheme_str()? {
            "http" => (false, 80),
            "https" => (true, 443),
            _ => return None,
        };
        Some(Self {
            tls,
            host: bare_host(uri.host()?),
            port: uri.port_u16().unwrap_or(default_port),
        })
    }
}

/// A connection to an origin that may serve the next request to it, as long
/// as workerd makes it on the same connection.
struct Kept {
    origin: Origin,
    dialed: Dialed,
    sender: SendRequest<Incoming>,
    since: Instant,
}

impl Filter {
    async fn answer(
        &self,
        request: Request<Incoming>,
        kept: &Mutex<Option<Kept>>,
    ) -> Result<Response<Body>, Failure> {
        let connect = request.method() == Method::CONNECT;
        let answered = match connect {
            true => self.connect(request).await,
            false => self.fetch(request, kept).await,
        };
        match answered {
            Err(Failure::Refused(reason)) => {
                self.refusals[reason as usize].fetch_add(1, Ordering::Relaxed);
                self.news.notify_one();
                Ok(refusal(reason))
            }
            // workerd fails the `connect()` on any status but a success.
            Err(Failure::Unreached) if connect => Ok(status(StatusCode::BAD_GATEWAY)),
            answered => answered,
        }
    }

    /// Joins the caller to a TCP connection to the `CONNECT`'s target.
    async fn connect(&self, mut request: Request<Incoming>) -> Result<Response<Body>, Failure> {
        let target = request.uri();
        let (Some(host), Some(port)) = (target.host(), target.port_u16()) else {
            return Ok(status(StatusCode::BAD_REQUEST));
        };
        let stream = (self.dial(&bare_host(host), port, Call::Connect).await?).stream;
        let caller = hyper::upgrade::on(&mut request);
        tokio::spawn(async move {
            if let Ok(caller) = caller.await {
                tunnel(caller, stream).await;
            }
        });
        Ok(status(StatusCode::OK))
    }

    async fn fetch(
        &self,
        mut request: Request<Incoming>,
        kept: &Mutex<Option<Kept>>,
    ) -> Result<Response<Body>, Failure> {
        let Some(origin) = Origin::of(request.uri()) else {
            return Ok(status(StatusCode::BAD_REQUEST));
        };
        let target = self.route(&origin.host, origin.port, Call::Fetch)?;
        // As workerd does itself: the URL names the host, whatever `Host` the
        // Worker set.
        let authority = match (request.uri().host(), request.uri().port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (host, _) => host.unwrap_or_default().to_string(),
        };
        let path = (request.uri().path_and_query())
            .map_or(Uri::from_static("/"), |path| Uri::from(path.clone()));
        let upgrade = request.headers().get(header::UPGRADE).cloned();
        let caller = (upgrade.is_some()).then(|| hyper::upgrade::on(&mut request));
        *request.uri_mut() = path;
        *request.version_mut() = Version::HTTP_11;
        let headers = request.headers_mut();
        strip_connection_headers(headers);
        strip_identity_headers(headers, target.is_some());
        let Ok(host) = HeaderValue::from_str(&authority) else {
            return Ok(status(StatusCode::BAD_REQUEST));
        };
        headers.insert(header::HOST, host);
        if let Some(upgrade) = upgrade {
            headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            headers.insert(header::UPGRADE, upgrade);
        }

        let (dialed, sender, mut response) = self.send(&origin, request, kept).await?;
        let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        let upgrade = response.headers().get(header::UPGRADE).cloned();
        strip_connection_headers(response.headers_mut());
        response.headers_mut().remove(REFUSED_HEADER);
        if switched {
            let Some(caller) = caller else {
                return Err(Failure::Unreached);
            };
            let server = hyper::upgrade::on(&mut response);
            tokio::spawn(async move {
                if let Ok((caller, server)) = tokio::try_join!(caller, server) {
                    tunnel(caller, TokioIo::new(server)).await;
                }
            });
            let headers = response.headers_mut();
            headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            if let Some(upgrade) = upgrade {
                headers.insert(header::UPGRADE, upgrade);
            }
        } else {
            *kept.lock().await = Some(Kept {
                origin,
                dialed,
                sender,
                since: Instant::now(),
            });
        }
        Ok(response.map(Either::Left))
    }

    /// Sends `request` on the connection kept for `origin`, or a new one.
    async fn send(
        &self,
        origin: &Origin,
        mut request: Request<Incoming>,
        kept: &Mutex<Option<Kept>>,
    ) -> Result<(Dialed, SendRequest<Incoming>, Response<Incoming>), Failure> {
        let kept = kept.lock().await.take().filter(|kept| {
            kept.origin == *origin && kept.since.elapsed() < REUSE && kept.sender.is_ready()
        });
        if let Some(mut kept) = kept
            && self.still_leads_to(origin, kept.dialed).await?
        {
            match kept.sender.try_send_request(request).await {
                Ok(response) => return Ok((kept.dialed, kept.sender, response)),
                // Given back only when none of it was sent.
                Err(mut error) => request = error.take_message().ok_or(Failure::Unreached)?,
            }
        }
        let Connection {
            dialed,
            name,
            stream,
        } = (self.dial(&origin.host, origin.port, Call::Fetch)).await?;
        let mut sender = match origin.tls {
            false => handshake(stream).await?,
            true => {
                let connector = self.tls.as_ref().ok_or(Failure::Unreached)?;
                // SNI takes no root dot.
                let name = name.trim_end_matches('.').to_string();
                let name = ServerName::try_from(name).map_err(|_| Failure::Unreached)?;
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, stream))
                    .await
                    .map_err(|_| Failure::Unreached)?
                    .map_err(|_| Failure::Unreached)?;
                handshake(stream).await?
            }
        };
        let response = (sender.send_request(request).await).map_err(|_| Failure::Unreached)?;
        Ok((dialed, sender, response))
    }

    /// Whether a call to `origin` may still go to `dialed`, where a kept
    /// connection leads. A machine that left the tailnet ends none of its
    /// connections, and nobody answers on them any more.
    async fn still_leads_to(&self, origin: &Origin, dialed: Dialed) -> Result<bool, Failure> {
        let policy = self.policy.read().unwrap().clone();
        let target =
            (policy.route(&origin.host, origin.port, Call::Fetch)).map_err(Failure::Refused)?;
        Ok(match (dialed, target, &policy.machine_socket) {
            (Dialed::Public(address), None, _) => self.check_address(address).is_ok(),
            (Dialed::Tailnet(address), Some(target), Some(socket)) => {
                let confirmed =
                    tailnet::still_at(&policy, socket, &target, address, origin.port, Call::Fetch);
                (tokio::time::timeout(CONNECT_TIMEOUT, confirmed).await).unwrap_or(false)
            }
            _ => false,
        })
    }

    /// Connects to `host`: through the App's machine when it is a declared
    /// tailnet destination, else to its first permitted address that answers.
    /// Only an address that just passed is ever dialed.
    async fn dial(&self, host: &str, port: u16, call: Call) -> Result<Connection, Failure> {
        if self.route(host, port, call)?.is_some() {
            let (name, address, stream) = self.dial_tailnet(host, port, call).await?;
            return Ok(Connection {
                dialed: Dialed::Tailnet(address),
                name,
                stream: Stream::Right(stream),
            });
        }
        let addresses =
            tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| Failure::Unreached)?
                .map_err(|_| Failure::Unreached)?;
        let mut failure = None;
        for address in addresses {
            if let Err(refused) = self.check_address(address) {
                failure.get_or_insert(refused);
                continue;
            }
            // A permitted address that doesn't answer outweighs a refusal.
            failure = Some(Failure::Unreached);
            if let Ok(Ok(stream)) =
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await
            {
                let _ = stream.set_nodelay(true);
                return Ok(Connection {
                    dialed: Dialed::Public(address),
                    name: host.to_string(),
                    stream: Stream::Left(stream),
                });
            }
        }
        Err(failure.unwrap_or(Failure::Unreached))
    }

    /// Has the App's machine connect to the declared `host`, a second time
    /// when it hears nothing for a while. Each attempt goes by the policy and
    /// the tailnet as they are then, and a refusal of the second ends both.
    async fn dial_tailnet(
        &self,
        host: &str,
        port: u16,
        call: Call,
    ) -> Result<(String, IpAddr, TokioIo<Upgraded>), Failure> {
        let attempt = || async {
            let policy = self.policy.read().unwrap().clone();
            let target = policy.route(host, port, call).map_err(Failure::Refused)?;
            let (Some(target), Some(socket)) = (target, &policy.machine_socket) else {
                return Err(Failure::Refused(Reason::Tailnet));
            };
            tailnet::dial(&policy, socket, &target, port, call).await
        };
        let attempts = async {
            let first = attempt();
            tokio::pin!(first);
            if let Ok(dialed) = tokio::time::timeout(SECOND_ATTEMPT, &mut first).await {
                return dialed;
            }
            let second = attempt();
            tokio::pin!(second);
            tokio::select! {
                dialed = &mut first => match dialed {
                    Ok(stream) => Ok(stream),
                    Err(_) => second.await,
                },
                dialed = &mut second => match dialed {
                    Err(Failure::Unreached) => first.await,
                    dialed => dialed,
                },
            }
        };
        (tokio::time::timeout(CONNECT_TIMEOUT, attempts).await).unwrap_or(Err(Failure::Unreached))
    }

    fn route(&self, host: &str, port: u16, call: Call) -> Result<Option<Target>, Failure> {
        (self.policy.read().unwrap().route(host, port, call)).map_err(Failure::Refused)
    }

    fn check_address(&self, address: std::net::SocketAddr) -> Result<(), Failure> {
        let refused = self.policy.read().unwrap().refuse(address);
        refused.map_or(Ok(()), |reason| Err(Failure::Refused(reason)))
    }

    /// Tells organismd it listens, then of each policy it took up and each
    /// refusal.
    async fn report(&self) -> std::io::Result<()> {
        let mut organismd = tokio::io::stdout();
        loop {
            for _ in 0..self.taken_up.swap(0, Ordering::Relaxed) {
                organismd.write_all(&[READY]).await?;
            }
            for reason in Reason::ALL {
                let mut count = self.refusals[reason as usize].swap(0, Ordering::Relaxed);
                while count > 0 {
                    let some = count.min(1024);
                    organismd
                        .write_all(&vec![reason.byte(); some as usize])
                        .await?;
                    count -= some;
                }
            }
            organismd.flush().await?;
            self.news.notified().await;
        }
    }
}

/// Joins the connection workerd upgraded to `server`.
async fn tunnel(caller: Upgraded, server: impl AsyncRead + AsyncWrite) {
    if let Ok(parts) = caller.downcast::<TokioIo<UnixStream>>() {
        let _ = join(parts.io.into_inner(), &parts.read_buf, server).await;
    }
}

/// Copies between `caller`, which already sent `first`, and `server`. The end
/// of either side is passed on, and the other goes on until it ends too, or
/// until `caller` is gone for good and nobody is left to read.
async fn join(
    mut caller: UnixStream,
    first: &[u8],
    server: impl AsyncRead + AsyncWrite,
) -> std::io::Result<()> {
    let fd = caller.as_raw_fd();
    let (mut from_caller, mut to_caller) = caller.split();
    let (mut from_server, mut to_server) = tokio::io::split(server);
    let up = async {
        to_server.write_all(first).await?;
        tokio::io::copy(&mut from_caller, &mut to_server).await?;
        to_server.shutdown().await
    };
    let down = async {
        tokio::io::copy(&mut from_server, &mut to_caller).await?;
        to_caller.shutdown().await
    };
    tokio::pin!(up, down);
    tokio::select! {
        sent = &mut up => {
            // A server that stopped reading may have said why.
            let received = tokio::select! {
                received = down => received,
                () = hung_up(fd) => Ok(()),
            };
            sent.and(received)
        }
        received = &mut down => {
            received?;
            up.await
        }
    }
}

/// Waits until the other end of the Unix socket `fd`, which must stay open
/// meanwhile, closed both ways. A read can't tell that from a half-close.
async fn hung_up(fd: RawFd) {
    loop {
        tokio::time::sleep(HANG_UP_POLL).await;
        let mut poll = libc::pollfd {
            fd,
            events: 0,
            revents: 0,
        };
        // SAFETY: `poll` is one valid pollfd, and a timeout of 0 never blocks.
        unsafe { libc::poll(&mut poll, 1, 0) };
        if poll.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return;
        }
    }
}

async fn handshake<S>(stream: S) -> Result<SendRequest<Incoming>, Failure>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (sender, connection) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .max_headers(MAX_HEADERS)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| Failure::Unreached)?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(sender)
}

/// Removes the headers that speak of one connection only, those its
/// `Connection` header names among them.
fn strip_connection_headers(headers: &mut HeaderMap) {
    // A chunked body's stated length counts for nothing (RFC 9112, 6.3), but
    // hyper would frame the body it passes on by it.
    if headers.contains_key(header::TRANSFER_ENCODING) {
        headers.remove(header::CONTENT_LENGTH);
    }
    let named: Vec<HeaderName> = (headers.get_all(header::CONNECTION).iter())
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ] {
        headers.remove(name);
    }
}

/// Removes the headers by which a proxy in front of the destination says who
/// calls, which a Worker could only forge: Tailscale Serve's everywhere, and
/// on the tailnet the others that organismd's own Apps and most servers
/// believe.
fn strip_identity_headers(headers: &mut HeaderMap, tailnet: bool) {
    const FORWARDED: [&str; 6] = [
        "forwarded",
        "x-forwarded-for",
        "x-real-ip",
        "cf-connecting-ip",
        "cf-connecting-ipv6",
        "true-client-ip",
    ];
    let forged: Vec<HeaderName> = (headers.keys())
        .filter(|name| {
            let name = name.as_str();
            name.starts_with("tailscale-")
                || tailnet && (name.starts_with("cf-access-") || FORWARDED.contains(&name))
        })
        .cloned()
        .collect();
    for name in forged {
        headers.remove(name);
    }
}

fn bare_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

fn status(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Either::Right(Full::default()));
    *response.status_mut() = status;
    response
}

/// The answer to a call the policy refuses.
fn refusal(reason: Reason) -> Response<Body> {
    let text = format!(
        "organismd refused this outbound call: {}\n",
        reason.message()
    );
    let mut response = status(StatusCode::FORBIDDEN);
    *response.body_mut() = Either::Right(Full::from(text));
    let headers = response.headers_mut();
    headers.insert(REFUSED_HEADER, HeaderValue::from_static(reason.name()));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// The filter's arguments on the command line.
#[derive(clap::Args)]
pub struct Args {
    /// The Unix socket to listen on.
    #[arg(long)]
    pub socket: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn a_tunnel_outlives_a_half_close_but_not_its_caller() {
        let (mut caller, end) = UnixStream::pair().unwrap();
        let (mut server, server_end) = tokio::io::duplex(64);
        let joined = tokio::spawn(join(end, b"he", server_end));
        caller.write_all(b"llo").await.unwrap();
        caller.shutdown().await.unwrap();
        let mut sent = String::new();
        server.read_to_string(&mut sent).await.unwrap();
        assert_eq!(sent, "hello");
        tokio::time::sleep(2 * HANG_UP_POLL).await;
        assert!(!joined.is_finished());
        server.write_all(b"answer").await.unwrap();
        drop(server);
        let mut answer = String::new();
        caller.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "answer");
        joined.await.unwrap().unwrap();

        // What the caller sent before it left still arrives, and a server that
        // never answers holds nothing open.
        let (mut caller, end) = UnixStream::pair().unwrap();
        let (mut server, server_end) = tokio::io::duplex(64);
        let joined = tokio::spawn(join(end, b"", server_end));
        caller.write_all(b"bye").await.unwrap();
        drop(caller);
        let mut sent = String::new();
        server.read_to_string(&mut sent).await.unwrap();
        assert_eq!(sent, "bye");
        let joined = tokio::time::timeout(10 * HANG_UP_POLL, joined).await;
        joined.expect("the tunnel ends").unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_tunnel_passes_on_what_a_server_said_before_it_left() {
        // Either direction may be polled first.
        for _ in 0..32 {
            let (mut caller, end) = UnixStream::pair().unwrap();
            let (mut server, server_end) = tokio::io::duplex(64);
            server.write_all(b"too much").await.unwrap();
            drop(server);
            let joined = tokio::spawn(join(end, b"more", server_end));
            let mut answer = String::new();
            caller.read_to_string(&mut answer).await.unwrap();
            assert_eq!(answer, "too much");
            assert!(joined.await.unwrap().is_err());
        }
    }

    /// What the fake `tailscaled` answers a `dial` with.
    #[derive(Clone, Copy)]
    enum Answer {
        Connected,
        /// Connected, as 1 in 300 is, but never heard of.
        Silent,
        DialItYourself,
        /// A success that isn't a protocol upgrade.
        Ok,
    }

    /// A `tailscaled` whose LocalAPI answers the filter.
    struct Machine {
        _dir: tempfile::TempDir,
        socket: PathBuf,
        status: Arc<std::sync::Mutex<serde_json::Value>>,
        /// The address and port of each `dial`, oldest first.
        dialed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Machine {
        /// `answers` are its next ones to a `dial`, which are `Connected`
        /// after them.
        fn start(answers: &[Answer]) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let socket = dir.path().join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            let status = Arc::new(std::sync::Mutex::new(serde_json::json!({
                "BackendState": "Running",
                "MagicDNSSuffix": "tailnet-1234.ts.net",
                "Self": {
                    "DNSName": "shop.tailnet-1234.ts.net.",
                    "TailscaleIPs": ["100.64.0.1", "fd7a:115c:a1e0::1"],
                },
                "Peer": {
                    "nodekey:db": {
                        "DNSName": "db.tailnet-1234.ts.net.",
                        "TailscaleIPs": ["100.64.0.2", "fd7a:115c:a1e0::2"],
                        "InNetworkMap": true,
                    },
                },
            })));
            let dialed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let answers: VecDeque<Answer> = answers.iter().copied().collect();
            let answers = Arc::new(std::sync::Mutex::new(answers));
            tokio::spawn({
                let (status, dialed) = (status.clone(), dialed.clone());
                async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let (status, dialed) = (status.clone(), dialed.clone());
                        tokio::spawn(answer(stream, status, dialed, answers.clone()));
                    }
                }
            });
            Self {
                _dir: dir,
                socket,
                status,
                dialed,
            }
        }

        fn filter(&self, ports: &[u16]) -> Filter {
            Filter {
                policy: RwLock::new(Policy {
                    destinations: vec![policy::Destination {
                        worker: None,
                        machine: Some("db".into()),
                        ports: Some(ports.to_vec()),
                    }],
                    machine_socket: Some(self.socket.clone()),
                    ..Policy::default()
                }),
                tls: None,
                refusals: Default::default(),
                taken_up: AtomicU64::new(0),
                news: Notify::new(),
            }
        }

        fn dialed(&self) -> Vec<String> {
            self.dialed.lock().unwrap().clone()
        }
    }

    async fn answer(
        mut stream: UnixStream,
        status: Arc<std::sync::Mutex<serde_json::Value>>,
        dialed: Arc<std::sync::Mutex<Vec<String>>>,
        answers: Arc<std::sync::Mutex<VecDeque<Answer>>>,
    ) {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap().into());
        }
        if !head.starts_with("POST /localapi/v0/dial ") {
            let body = match head.starts_with("GET /localapi/v0/status ") {
                true => status.lock().unwrap().to_string(),
                // No name resolves.
                false => "{}".to_string(),
            };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            stream.write_all((head + &body).as_bytes()).await.unwrap();
            return;
        }
        let header = |name: &str| {
            let line = (head.lines())
                .find(|line| line.to_ascii_lowercase().starts_with(&format!("{name}:")));
            line.unwrap().split_once(": ").unwrap().1.to_string()
        };
        assert_eq!(header("dial-network"), "tcp");
        (dialed.lock().unwrap()).push(format!("{} {}", header("dial-host"), header("dial-port")));
        let answer = (answers.lock().unwrap().pop_front()).unwrap_or(Answer::Connected);
        let head = match answer {
            Answer::Silent => return std::future::pending().await,
            Answer::Connected => {
                "101 Switching Protocols\r\nUpgrade: ts-dial\r\nConnection: upgrade\r\n\r\nhello"
            }
            Answer::DialItYourself => {
                "200 OK\r\nDial-Self: true\r\nDial-Addr: 1.2.3.4:80\r\nContent-Length: 0\r\n\r\n"
            }
            Answer::Ok => "200 OK\r\nContent-Length: 0\r\n\r\n",
        };
        (stream
            .write_all(format!("HTTP/1.1 {head}").as_bytes())
            .await)
            .unwrap();
    }

    /// What a call to `host` comes to: what the destination says first, or why
    /// it was refused.
    async fn call(filter: &Filter, host: &str, port: u16) -> Result<String, Option<Reason>> {
        match filter.dial(host, port, Call::Connect).await {
            Ok(mut dialed) => {
                let mut hello = [0; 5];
                dialed.stream.read_exact(&mut hello).await.unwrap();
                Ok(String::from_utf8(hello.to_vec()).unwrap())
            }
            Err(Failure::Refused(reason)) => Err(Some(reason)),
            Err(Failure::Unreached) => Err(None),
        }
    }

    #[tokio::test]
    async fn only_a_confirmed_address_is_dialed() {
        let machine = Machine::start(&[]);
        let filter = machine.filter(&[5432]);
        let hello = Ok("hello".to_string());
        assert_eq!(call(&filter, "db", 5432).await, hello);
        assert_eq!(call(&filter, "DB.tailnet-1234.ts.net.", 5432).await, hello);
        assert_eq!(machine.dialed(), ["100.64.0.2 5432", "100.64.0.2 5432"]);

        // Undeclared ports, names and addresses.
        for (host, port) in [
            ("db.tailnet-1234.ts.net", 5433),
            ("example.ts.net", 5432),
            ("100.64.0.2", 5432),
            ("fd7a:115c:a1e0::2", 5432),
            ("100.64.0.9", 5432),
            ("fd7a:115c:a1e0::9", 5432),
            ("100.100.100.100", 53),
            ("100.64.0.1", 443),
            ("fd7a:115c:a1e0::1", 443),
        ] {
            let called = call(&filter, host, port).await;
            assert_eq!(called, Err(Some(Reason::Tailnet)), "{host}:{port}");
        }
        // A peer the policy hides, and one at an address that isn't a peer's.
        for peer in [
            serde_json::json!({}),
            serde_json::json!({ "TailscaleIPs": ["100.100.100.100"] }),
            serde_json::json!({ "TailscaleIPs": ["100.64.0.1", "fd7a:115c:a1e0::1"] }),
            serde_json::json!({ "TailscaleIPs": null }),
        ] {
            let mut peer = peer;
            peer["DNSName"] = match peer.as_object().unwrap().is_empty() {
                true => "another.tailnet-1234.ts.net.".into(),
                false => "db.tailnet-1234.ts.net.".into(),
            };
            peer["InNetworkMap"] = true.into();
            machine.status.lock().unwrap()["Peer"] = serde_json::json!({ "nodekey:db": peer });
            let called = call(&filter, "db", 5432).await;
            assert_eq!(called, Err(Some(Reason::Unseen)), "{peer}");
        }
        assert_eq!(machine.dialed().len(), 2);
    }

    #[tokio::test]
    async fn a_kept_connection_needs_its_address_confirmed_again() {
        let machine = Machine::start(&[]);
        let filter = machine.filter(&[80]);
        let origin = Origin {
            tls: false,
            host: "db".into(),
            port: 80,
        };
        let dialed = (filter.dial("db", 80, Call::Fetch).await.unwrap()).dialed;
        assert!(filter.still_leads_to(&origin, dialed).await.unwrap());
        let change = |path: &str, value: serde_json::Value| {
            let mut status = machine.status.lock().unwrap();
            std::mem::replace(status.pointer_mut(path).unwrap(), value)
        };
        // Its device is another, it is gone, or nothing can be told.
        for (path, value) in [
            (
                "/Peer/nodekey:db/TailscaleIPs",
                serde_json::json!(["100.64.0.5"]),
            ),
            ("/Peer", serde_json::Value::Null),
            ("/BackendState", "NeedsLogin".into()),
        ] {
            let before = change(path, value);
            assert!(
                !filter.still_leads_to(&origin, dialed).await.unwrap(),
                "{path}"
            );
            change(path, before);
        }
        assert!(filter.still_leads_to(&origin, dialed).await.unwrap());
        filter.policy.write().unwrap().machine_socket = Some("/nowhere".into());
        assert!(!filter.still_leads_to(&origin, dialed).await.unwrap());
        assert_eq!(machine.dialed().len(), 1);
    }

    #[tokio::test]
    async fn only_a_protocol_upgrade_is_a_connection() {
        for answer in [Answer::DialItYourself, Answer::Ok] {
            let machine = Machine::start(&[answer]);
            let called = call(&machine.filter(&[80]), "db", 80).await;
            assert_eq!(called, Err(Some(Reason::Unseen)));
            assert_eq!(machine.dialed().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_silent_connection_gets_one_more_attempt() {
        let machine = Machine::start(&[Answer::Silent]);
        let began = Instant::now();
        let called = call(&machine.filter(&[80]), "db", 80).await;
        assert_eq!(called, Ok("hello".to_string()));
        assert!(began.elapsed() >= SECOND_ATTEMPT);
        assert_eq!(machine.dialed(), ["100.64.0.2 80", "100.64.0.2 80"]);
    }

    #[tokio::test]
    async fn the_second_attempt_confirms_the_destination_again() {
        // The peer is gone, its name leads to the machine itself, or the App
        // no longer declares it.
        for change in ["gone", "self", "undeclared"] {
            let machine = Machine::start(&[Answer::Silent]);
            let filter = machine.filter(&[80]);
            let calling = call(&filter, "db", 80);
            let changing = async {
                while machine.dialed().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let mut status = machine.status.lock().unwrap();
                match change {
                    "gone" => status["Peer"] = serde_json::Value::Null,
                    "self" => {
                        let own = status["Self"]["TailscaleIPs"].clone();
                        status["Peer"]["nodekey:db"]["TailscaleIPs"] = own;
                    }
                    _ => filter.policy.write().unwrap().destinations.clear(),
                }
            };
            let (called, ()) = tokio::join!(calling, changing);
            let reason = match change {
                // No longer declared, the bare name is nothing of the tailnet.
                "undeclared" => Reason::Tailnet,
                _ => Reason::Unseen,
            };
            assert_eq!(called, Err(Some(reason)), "{change}");
            assert_eq!(machine.dialed().len(), 1, "{change}");
        }
    }

    #[test]
    fn a_worker_cannot_say_who_calls() {
        let headers = || {
            HeaderMap::from_iter(
                [
                    "tailscale-user-login",
                    "tailscale-app-capabilities",
                    "cf-access-jwt-assertion",
                    "cf-access-authenticated-user-email",
                    "x-forwarded-for",
                    "forwarded",
                    "authorization",
                    "x-custom",
                ]
                .map(|name| (HeaderName::from_static(name), HeaderValue::from_static("x"))),
            )
        };
        let left = |tailnet| {
            let mut headers = headers();
            strip_identity_headers(&mut headers, tailnet);
            let mut left: Vec<_> = headers.keys().map(|name| name.to_string()).collect();
            left.sort();
            left
        };
        assert_eq!(left(true), ["authorization", "x-custom"]);
        assert!(
            !left(false)
                .iter()
                .any(|name| name.starts_with("tailscale-"))
        );
    }
}
