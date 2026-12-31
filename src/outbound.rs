//! The Outbound filter (ADR 0035): a process of its own for each App, which
//! workerd hands every outbound call of the App's Workers and which makes the
//! permitted ones.
//!
//! workerd speaks to it as to an HTTP forward proxy, over a private Unix
//! socket: `fetch` sends a request line with the whole URL, whose scheme alone
//! tells https from http, and `connect()` sends a `CONNECT`. The filter
//! resolves the name, checks every address ([`Policy`]) and dials the address
//! it checked, so no second lookup can change it. It verifies TLS itself. A
//! redirect is the Worker's to follow, and comes back as a new request.
//!
//! organismd starts it, writes it its [`Policy`] on standard input, one JSON
//! line each time it changes, and reads what it reports on standard output,
//! one byte each: [`READY`] once it listens, then a [`Reason`] for each
//! refusal. It never logs where a call went or what it carried.

pub(crate) mod policy;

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

use policy::{Policy, Reason};

/// What the filter reports once it listens.
pub(crate) const READY: u8 = b'+';

/// The header that tells a Worker the filter refused its call, and why. It is
/// taken off every other response, so no server can pretend to it.
const REFUSED_HEADER: HeaderName = HeaderName::from_static("organism-outbound-refused");

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// For each address tried, and again for the TLS handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after a response began its connection may serve another request.
const REUSE: Duration = Duration::from_secs(5);
/// How often a tunnel whose caller sent its last byte checks for its leaving.
const HANG_UP_POLL: Duration = Duration::from_secs(1);
/// hyper's own limit, 100, is lower than what workerd took by itself.
const MAX_HEADERS: usize = 1024;
/// Threads for the calls. An App's filter moves bytes and little more.
const WORKER_THREADS: usize = 2;

type Body = Either<Incoming, Full<Bytes>>;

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
        refused: Notify::new(),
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
    refused: Notify,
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
    address: std::net::SocketAddr,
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
                self.refused.notify_one();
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
        let (_, stream) = self.dial(&bare_host(host), port).await?;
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
        let Ok(host) = HeaderValue::from_str(&authority) else {
            return Ok(status(StatusCode::BAD_REQUEST));
        };
        headers.insert(header::HOST, host);
        if let Some(upgrade) = upgrade {
            headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            headers.insert(header::UPGRADE, upgrade);
        }

        let (address, sender, mut response) = self.send(&origin, request, kept).await?;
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
                address,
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
    ) -> Result<
        (
            std::net::SocketAddr,
            SendRequest<Incoming>,
            Response<Incoming>,
        ),
        Failure,
    > {
        self.check_name(&origin.host)?;
        let kept = kept.lock().await.take().filter(|kept| {
            kept.origin == *origin
                && kept.since.elapsed() < REUSE
                && kept.sender.is_ready()
                && self.check_address(kept.address).is_ok()
        });
        if let Some(mut kept) = kept {
            match kept.sender.try_send_request(request).await {
                Ok(response) => return Ok((kept.address, kept.sender, response)),
                // Given back only when none of it was sent.
                Err(mut error) => request = error.take_message().ok_or(Failure::Unreached)?,
            }
        }
        let (address, stream) = self.dial(&origin.host, origin.port).await?;
        let mut sender = match origin.tls {
            false => handshake(stream).await?,
            true => {
                let connector = self.tls.as_ref().ok_or(Failure::Unreached)?;
                // SNI takes no root dot.
                let name = origin.host.trim_end_matches('.').to_string();
                let name = ServerName::try_from(name).map_err(|_| Failure::Unreached)?;
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, stream))
                    .await
                    .map_err(|_| Failure::Unreached)?
                    .map_err(|_| Failure::Unreached)?;
                handshake(stream).await?
            }
        };
        let response = (sender.send_request(request).await).map_err(|_| Failure::Unreached)?;
        Ok((address, sender, response))
    }

    /// Connects to the first permitted address of `host` that answers. Only
    /// an address the policy just passed is ever dialed.
    async fn dial(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(std::net::SocketAddr, TcpStream), Failure> {
        self.check_name(host)?;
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
                return Ok((address, stream));
            }
        }
        Err(failure.unwrap_or(Failure::Unreached))
    }

    fn check_name(&self, host: &str) -> Result<(), Failure> {
        let refused = self.policy.read().unwrap().refuse_name(host);
        refused.map_or(Ok(()), |reason| Err(Failure::Refused(reason)))
    }

    fn check_address(&self, address: std::net::SocketAddr) -> Result<(), Failure> {
        let refused = self.policy.read().unwrap().refuse(address);
        refused.map_or(Ok(()), |reason| Err(Failure::Refused(reason)))
    }

    /// Tells organismd it listens, then of each refusal.
    async fn report(&self) -> std::io::Result<()> {
        let mut organismd = tokio::io::stdout();
        organismd.write_all(&[READY]).await?;
        organismd.flush().await?;
        loop {
            self.refused.notified().await;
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
}
