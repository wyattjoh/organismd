//! The socket an Instance posts its spans to, and the little HTTP server on it.
//!
//! workerd holds a batch until it is answered, so a slow receiver costs the App
//! memory: a batch is answered as soon as it is read and decoded afterwards. One
//! that can't be taken is answered with an error and counted as dropped. Every
//! bound here is against an Instance that sends whatever it likes.

use std::convert::Infallible;
use std::fs::{self, Permissions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http_body_util::{BodyExt as _, Empty};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{CONTENT_ENCODING, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{Invocation, Metrics, Source, otlp};

/// The largest body taken. workerd's batches can near 2 MiB.
const MAX_BODY_BYTES: usize = 3 * 1024 * 1024;
/// Bytes of bodies being read, waiting or decoding, across all Instances.
const BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Of those, one Instance's.
const SHARE_BYTES: usize = 24 * 1024 * 1024;
/// The last of the budget, which an Instance already holding
/// [`RESERVE_HELD_BYTES`] may not take from, so that those sending much leave
/// room for the others.
const RESERVE_BYTES: usize = 16 * 1024 * 1024;
const RESERVE_HELD_BYTES: usize = 4 * 1024 * 1024;
/// The most a body holds of the budget beyond what has arrived of it.
const GROWTH_BYTES: usize = 256 * 1024;
/// workerd makes at most 16 exports at once.
const MAX_CONNECTIONS: usize = 16;
/// Batches of one Instance being read, waiting or decoding: every export
/// workerd has under way, and some that still wait. Their bytes are bounded by
/// [`SHARE_BYTES`], so 16 at once fit only when they average at most 1.5 MiB,
/// and while others hold the budget only up to [`RESERVE_HELD_BYTES`] and a
/// little. What doesn't fit is refused with 503 and counted as dropped.
const MAX_WAITING: usize = 24;
/// Batches decoding at once, across all Instances.
const MAX_DECODING: usize = 2;
/// How long a connection has to send its one request and take the answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REFUSAL: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";

/// Where a receiver puts what it learns: [`Metrics`].
pub trait Sink: Send + Sync + 'static {
    fn record(&self, source: &Source, invocations: &[Invocation]);
    fn dropped(&self, source: &Source);
    fn exporter_dropped(&self, source: &Source);
}

impl Sink for Metrics {
    fn record(&self, source: &Source, invocations: &[Invocation]) {
        Metrics::record(self, source, invocations);
    }

    fn dropped(&self, source: &Source) {
        Metrics::dropped(self, source);
    }

    fn exporter_dropped(&self, source: &Source) {
        Metrics::exporter_dropped(self, source);
    }
}

/// What the receivers of all Instances share.
#[derive(Clone)]
pub struct Receivers {
    sink: Arc<dyn Sink>,
    budget: Arc<Semaphore>,
    decoding: Arc<Semaphore>,
    request_timeout: Duration,
    /// Held by whatever may still record, for [`Receivers::drained`].
    recording: watch::Sender<()>,
}

impl Receivers {
    pub fn new(sink: Arc<dyn Sink>) -> Self {
        Self {
            sink,
            budget: Arc::new(Semaphore::new(BUDGET_BYTES)),
            decoding: Arc::new(Semaphore::new(MAX_DECODING)),
            request_timeout: REQUEST_TIMEOUT,
            recording: watch::Sender::new(()),
        }
    }

    /// Waits until every dropped [`Receiver`] has recorded what it had taken.
    /// It never ends while one is kept.
    pub async fn drained(&self) {
        self.recording.closed().await;
    }

    /// Binds a socket for one Instance, in a private directory of its own,
    /// which is all its sandbox is granted. Nothing is answered until
    /// [`Socket::serve`].
    pub fn bind(&self) -> io::Result<Socket> {
        let (directory, path) = match private_directory(&std::env::temp_dir()) {
            // A long TMPDIR would not fit in a socket address.
            Ok((_, path)) if path.as_os_str().as_bytes().len() > max_socket_path() => {
                private_directory(Path::new("/tmp"))?
            }
            made => made?,
        };
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        Ok(Socket {
            listener,
            path,
            directory,
            receivers: self.clone(),
        })
    }
}

/// A new 0700 directory in `parent` and the socket path in it, resolved, as
/// Landlock and workerd both need it.
fn private_directory(parent: &Path) -> io::Result<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::Builder::new()
        .prefix("organism-otlp-")
        .tempdir_in(parent)?;
    fs::set_permissions(directory.path(), Permissions::from_mode(0o700))?;
    let path = directory.path().canonicalize()?.join("otlp.sock");
    Ok((directory, path))
}

/// The longest path a Unix socket may have: one byte goes to the NUL.
fn max_socket_path() -> usize {
    // SAFETY: sockaddr_un is plain old data, valid when zeroed.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len() - 1
}

/// A bound socket that isn't served yet.
pub struct Socket {
    listener: UnixListener,
    path: PathBuf,
    directory: tempfile::TempDir,
    receivers: Receivers,
}

impl Socket {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn directory(&self) -> &Path {
        self.path.parent().expect("the socket is in its directory")
    }

    /// Counts what arrives as `source`'s until the receiver is dropped.
    pub fn serve(self, source: Source) -> Receiver {
        let closing = CancellationToken::new();
        let source = Arc::new(source);
        let (batches, waiting) = mpsc::channel(MAX_WAITING);
        let instance = Arc::new(Instance {
            source: source.clone(),
            receivers: self.receivers.clone(),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            slots: Arc::new(Semaphore::new(MAX_WAITING)),
            share: Arc::new(Semaphore::new(SHARE_BYTES)),
            batches,
            _recording: self.receivers.recording.subscribe(),
        });
        let recording = self.receivers.recording.subscribe();
        let decoding = decode(waiting, source.clone(), self.receivers.clone());
        tokio::spawn(async move {
            let _recording = recording;
            decoding.await;
        });
        tokio::spawn(accept(
            self.listener,
            self.directory,
            instance,
            closing.clone(),
        ));
        Receiver {
            #[cfg(test)]
            path: self.path,
            source,
            sink: self.receivers.sink,
            _closing: closing.drop_guard(),
        }
    }
}

/// One Instance's receiver. Keep it until the Instance is reaped: dropping it
/// takes what the Instance had already sent and then removes the socket.
pub struct Receiver {
    #[cfg(test)]
    path: PathBuf,
    source: Arc<Source>,
    sink: Arc<dyn Sink>,
    _closing: DropGuard,
}

impl Receiver {
    #[cfg(test)]
    pub(crate) fn socket(&self) -> &Path {
        &self.path
    }

    /// To be called when workerd says it dropped spans.
    pub fn exporter_dropped(&self) -> impl Fn() + Send + 'static {
        let (source, sink) = (self.source.clone(), self.sink.clone());
        move || sink.exporter_dropped(&source)
    }
}

struct Instance {
    source: Arc<Source>,
    receivers: Receivers,
    connections: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    share: Arc<Semaphore>,
    batches: mpsc::Sender<Batch>,
    _recording: watch::Receiver<()>,
}

impl Instance {
    fn dropped(&self) {
        self.receivers.sink.dropped(&self.source);
    }
}

/// A body that was answered and waits to be decoded, with what it holds.
struct Batch {
    body: Vec<u8>,
    _slot: OwnedSemaphorePermit,
    _bytes: Taken,
}

/// The bytes a body holds of its Instance's share and of the shared budget.
struct Taken {
    share: OwnedSemaphorePermit,
    budget: OwnedSemaphorePermit,
}

impl Taken {
    fn new(instance: &Instance, bytes: usize) -> Option<Self> {
        let take = |from: &Arc<Semaphore>| from.clone().try_acquire_many_owned(bytes as u32).ok();
        let share = take(&instance.share)?;
        let budget = take(&instance.receivers.budget)?;
        // What the Instance held before this, and what its other connections
        // take meanwhile, which can only refuse the more.
        let held = SHARE_BYTES - instance.share.available_permits() - bytes;
        let reserved = instance.receivers.budget.available_permits() < RESERVE_BYTES;
        if bytes > 0 && held >= RESERVE_HELD_BYTES && reserved {
            return None;
        }
        Some(Self { share, budget })
    }

    fn add(&mut self, more: Self) {
        self.share.merge(more.share);
        self.budget.merge(more.budget);
    }
}

async fn accept(
    listener: UnixListener,
    directory: tempfile::TempDir,
    instance: Arc<Instance>,
    closing: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            () = closing.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => admit(stream, &instance),
            // Out of descriptors, say: don't spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    // workerd's last exports may still be in the backlog.
    if let Ok(listener) = listener.into_std() {
        for _ in 0..MAX_CONNECTIONS {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stream.set_nonblocking(true).is_ok()
                && let Ok(stream) = UnixStream::from_std(stream)
            {
                admit(stream, &instance);
            }
        }
    }
    drop(directory);
}

fn admit(stream: UnixStream, instance: &Arc<Instance>) {
    let Ok(connection) = instance.connections.clone().try_acquire_owned() else {
        instance.dropped();
        // It does not block, and the empty send buffer takes these few bytes.
        if let Ok(mut stream) = stream.into_std() {
            let _ = stream.write(REFUSAL);
        }
        return;
    };
    let instance = instance.clone();
    tokio::spawn(async move {
        let _connection = connection;
        let timeout = instance.receivers.request_timeout;
        // Set once the request is queued or counted as dropped.
        let counted = Arc::new(AtomicBool::new(false));
        let service = service_fn(|request| {
            let (instance, counted) = (instance.clone(), counted.clone());
            async move {
                let status = receive(request, &instance).await;
                if status != StatusCode::OK {
                    instance.dropped();
                }
                counted.store(true, Ordering::Relaxed);
                let mut response = Response::new(Empty::<Bytes>::new());
                *response.status_mut() = status;
                Ok::<_, Infallible>(response)
            }
        });
        // One request to a connection, so the deadline is the request's.
        let served = http1::Builder::new()
            .keep_alive(false)
            .max_buf_size(64 * 1024)
            .serve_connection(TokioIo::new(stream), service);
        let _ = tokio::time::timeout(timeout, served).await;
        if !counted.load(Ordering::Relaxed) {
            instance.dropped();
        }
    });
}

/// Reads one export and queues it, answering `200`, or says why it can't.
async fn receive(request: Request<Incoming>, instance: &Instance) -> StatusCode {
    let headers = request.headers();
    if request.method() != Method::POST || request.uri().path() != "/v1/traces" {
        return StatusCode::NOT_FOUND;
    }
    if headers.get(CONTENT_TYPE).map(|value| value.as_bytes()) != Some(b"application/x-protobuf")
        || headers.contains_key(CONTENT_ENCODING)
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE;
    }
    // A body of unknown length is refused before it is read.
    let Some(length) = request.body().size_hint().exact() else {
        return StatusCode::LENGTH_REQUIRED;
    };
    if length > MAX_BODY_BYTES as u64 {
        return StatusCode::PAYLOAD_TOO_LARGE;
    }
    let Ok(slot) = instance.slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    // Memory is taken as it arrives: a declared length holds nothing, so a
    // client that sends headers and no more keeps none from the others.
    let Some(mut taken) = Taken::new(instance, 0) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let mut body = Vec::new();
    let mut incoming = request.into_body();
    while let Some(frame) = incoming.frame().await {
        let Ok(frame) = frame else {
            return StatusCode::BAD_REQUEST;
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        // Doubling while small, never far past what arrived nor past what was
        // declared. What is set aside is taken before it is, so the share
        // bounds the memory itself.
        let end = body.len() + data.len();
        if end > body.capacity() {
            let ahead = (2 * end).min(end + GROWTH_BYTES);
            let capacity = ahead.min(length as usize).max(end);
            let Some(more) = Taken::new(instance, capacity - body.capacity()) else {
                return StatusCode::SERVICE_UNAVAILABLE;
            };
            taken.add(more);
            body.reserve_exact(capacity - body.len());
        }
        body.extend_from_slice(&data);
    }
    let batch = Batch {
        body,
        _slot: slot,
        _bytes: taken,
    };
    // The slots keep the queue from filling.
    match instance.batches.try_send(batch) {
        Ok(()) => StatusCode::OK,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Decodes one Instance's batches, one at a time and off the async threads.
async fn decode(mut waiting: mpsc::Receiver<Batch>, source: Arc<Source>, receivers: Receivers) {
    while let Some(batch) = waiting.recv().await {
        let Ok(turn) = receivers.decoding.clone().acquire_owned().await else {
            return;
        };
        let (source, sink) = (source.clone(), receivers.sink.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            match otlp::decode(&batch.body, &source.workers) {
                Ok(invocations) if invocations.is_empty() => {}
                Ok(invocations) => sink.record(&source, &invocations),
                Err(otlp::Malformed) => sink.dropped(&source),
            }
        })
        .await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::metrics::otlp::tests::{fetch, request};

    /// A [`Sink`] that keeps everything, for tests.
    #[derive(Default)]
    pub(crate) struct Recorded {
        pub(crate) invocations: Mutex<Vec<Invocation>>,
        /// Every Version a batch was recorded under.
        pub(crate) versions: Mutex<std::collections::BTreeSet<String>>,
        drops: Mutex<usize>,
        exporter: Mutex<usize>,
    }

    impl Recorded {
        pub(crate) fn drops(&self) -> usize {
            *self.drops.lock().unwrap()
        }

        fn counted(&self) -> usize {
            self.invocations.lock().unwrap().len()
        }
    }

    impl Sink for Recorded {
        fn record(&self, source: &Source, invocations: &[Invocation]) {
            self.versions.lock().unwrap().insert(source.version.clone());
            let mut all = self.invocations.lock().unwrap();
            all.extend(invocations.iter().cloned());
        }

        fn dropped(&self, _: &Source) {
            *self.drops.lock().unwrap() += 1;
        }

        fn exporter_dropped(&self, _: &Source) {
            *self.exporter.lock().unwrap() += 1;
        }
    }

    fn source() -> Source {
        Source {
            app: "shop".into(),
            created: 1,
            generation: 0,
            version: "v".into(),
            workers: vec!["shop".into()],
        }
    }

    struct Served {
        recorded: Arc<Recorded>,
        receivers: Receivers,
        receiver: Receiver,
        path: PathBuf,
    }

    fn served_with(change: impl FnOnce(&mut Receivers)) -> Served {
        let recorded = Arc::new(Recorded::default());
        let mut receivers = Receivers::new(recorded.clone());
        change(&mut receivers);
        let socket = receivers.bind().unwrap();
        let path = socket.path().to_owned();
        Served {
            receiver: socket.serve(source()),
            recorded,
            receivers,
            path,
        }
    }

    fn served() -> Served {
        served_with(|_| {})
    }

    fn head(length: usize) -> String {
        format!(
            "POST /v1/traces HTTP/1.1\r\nhost: localhost\r\n\
             content-type: application/x-protobuf\r\ncontent-length: {length}\r\n\r\n"
        )
    }

    /// Writes `parts` and returns the status answered, or 0 for a connection
    /// closed without an answer.
    async fn send(path: &Path, parts: &[&[u8]]) -> u16 {
        let mut stream = UnixStream::connect(path).await.unwrap();
        for part in parts {
            // A refusal may close before the rest is written.
            if stream.write_all(part).await.is_err() {
                break;
            }
        }
        status(&mut stream).await
    }

    async fn status(stream: &mut UnixStream) -> u16 {
        let mut answer = Vec::new();
        let read = stream.read_to_end(&mut answer);
        let _ = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("the receiver closes the connection");
        let answer = String::from_utf8_lossy(&answer);
        answer
            .split(' ')
            .nth(1)
            .map_or(0, |status| status.parse().unwrap())
    }

    async fn export(path: &Path, body: &[u8]) -> u16 {
        send(path, &[head(body.len()).as_bytes(), body]).await
    }

    async fn eventually(what: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !what() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("it happens");
    }

    #[tokio::test]
    async fn counts_a_batch() {
        let served = served();
        let body = request("shop", &[fetch(&[]), fetch(&[7; 8])]);
        assert_eq!(export(&served.path, &body).await, 200);
        eventually(|| served.recorded.counted() == 2).await;
        assert_eq!(served.recorded.drops(), 0);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&served.path), 0o600);
        assert_eq!(mode(served.path.parent().unwrap()), 0o700);
        assert!(served.path.as_os_str().len() <= max_socket_path());
    }

    #[tokio::test]
    async fn drained_once_what_was_taken_is_recorded() {
        let served = served();
        let body = request("shop", &[fetch(&[])]);
        let turns = served.receivers.decoding.clone();
        let held = turns.acquire_many_owned(MAX_DECODING as u32).await.unwrap();
        assert_eq!(export(&served.path, &body).await, 200);
        drop(served.receiver);
        let wait = Duration::from_millis(200);
        let early = tokio::time::timeout(wait, served.receivers.drained()).await;
        assert!(early.is_err(), "drained with a batch waiting");
        drop(held);
        served.receivers.drained().await;
        assert_eq!(served.recorded.counted(), 1);
    }

    #[tokio::test]
    async fn a_malformed_batch_is_answered_and_counted_as_dropped() {
        let served = served();
        assert_eq!(export(&served.path, &[0xff; 64]).await, 200);
        eventually(|| served.recorded.drops() == 1).await;
        assert_eq!(served.recorded.counted(), 0);
    }

    #[tokio::test]
    async fn refuses_what_is_no_export() {
        let served = served();
        let post = "POST /v1/traces HTTP/1.1\r\ncontent-type: application/x-protobuf\r\n";
        let refused = [
            ("GET /v1/traces HTTP/1.1\r\n\r\n".to_owned(), 404),
            (head(0).replace("/v1/traces", "/v1/logs"), 404),
            (head(0).replace("x-protobuf", "json"), 415),
            (
                format!("{post}content-encoding: gzip\r\ncontent-length: 0\r\n\r\n"),
                415,
            ),
            (format!("{post}transfer-encoding: chunked\r\n\r\n"), 411),
            (head(MAX_BODY_BYTES + 1), 413),
        ];
        for (index, (head, expected)) in refused.iter().enumerate() {
            assert_eq!(
                send(&served.path, &[head.as_bytes()]).await,
                *expected,
                "{head}"
            );
            assert_eq!(served.recorded.drops(), index + 1, "{head}");
        }
        assert_eq!(served.recorded.counted(), 0);
    }

    #[tokio::test]
    async fn drops_what_is_not_http() {
        let served = served();
        send(&served.path, &[b"\x00\x01 nonsense\r\n\r\n"]).await;
        eventually(|| served.recorded.drops() == 1).await;
        send(
            &served.path,
            &[b"POST /v1/traces HTTP/1.1\r\nx: ", &[b'a'; 1 << 20]],
        )
        .await;
        eventually(|| served.recorded.drops() == 2).await;
    }

    #[tokio::test]
    async fn closes_a_stalled_client() {
        let served = served_with(|receivers| {
            receivers.request_timeout = Duration::from_millis(200);
        });
        let head = head(100);
        for stalled in [&b""[..], &b"POST /v1/tr"[..], head.as_bytes()] {
            let before = served.recorded.drops();
            assert_eq!(send(&served.path, &[stalled]).await, 0, "{stalled:?}");
            eventually(|| served.recorded.drops() == before + 1).await;
        }
        // Its budget is free again.
        let free = served.receivers.budget.available_permits();
        assert_eq!(free, BUDGET_BYTES);
    }

    #[tokio::test]
    async fn refuses_more_connections_than_workerd_makes() {
        let served = served();
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            held.push(UnixStream::connect(&served.path).await.unwrap());
        }
        let mut extra = UnixStream::connect(&served.path).await.unwrap();
        assert_eq!(status(&mut extra).await, 503);
        assert_eq!(served.recorded.drops(), 1);
    }

    #[tokio::test]
    async fn refuses_a_body_the_budget_has_no_room_for() {
        let body = request("shop", &[fetch(&[])]);
        let served = served_with(|receivers| {
            receivers.budget = Arc::new(Semaphore::new(body.len() - 1));
        });
        assert_eq!(export(&served.path, &body).await, 503);
        assert_eq!(served.recorded.drops(), 1);
    }

    #[tokio::test]
    async fn keeps_only_so_many_batches_waiting() {
        let served = served();
        let decoding = served.receivers.decoding.clone();
        let held = decoding
            .acquire_many_owned(MAX_DECODING as u32)
            .await
            .unwrap();
        let body = request("shop", &[fetch(&[])]);
        for _ in 0..MAX_WAITING {
            // Answered although nothing is decoded.
            assert_eq!(export(&served.path, &body).await, 200);
        }
        assert_eq!(export(&served.path, &body).await, 503);
        assert_eq!(served.recorded.drops(), 1);
        let used = BUDGET_BYTES - served.receivers.budget.available_permits();
        assert_eq!(used, MAX_WAITING * body.len());
        drop(held);
        eventually(|| served.recorded.counted() == MAX_WAITING).await;
        eventually(|| served.receivers.budget.available_permits() == BUDGET_BYTES).await;
        assert_eq!(export(&served.path, &body).await, 200);
    }

    /// A batch of about a mebibyte.
    fn large() -> (Vec<u8>, usize) {
        let spans = (1 << 20) / fetch(&[]).len();
        let body = request("shop", &vec![fetch(&[]); spans]);
        assert!(body.len() >= 1 << 20, "{}", body.len());
        (body, spans)
    }

    /// Sends `count` exports of `body` at once, and returns their statuses.
    async fn at_once(path: &Path, body: &[u8], count: usize) -> Vec<u16> {
        let mut exports = tokio::task::JoinSet::new();
        for _ in 0..count {
            let (path, body) = (path.to_owned(), body.to_vec());
            exports.spawn(async move { export(&path, &body).await });
        }
        exports.join_all().await
    }

    #[tokio::test]
    async fn takes_every_export_workerd_makes_at_once() {
        let served = served();
        let decoding = served.receivers.decoding.clone();
        let held = decoding
            .acquire_many_owned(MAX_DECODING as u32)
            .await
            .unwrap();
        let (body, spans) = large();
        let statuses = at_once(&served.path, &body, MAX_CONNECTIONS).await;
        assert_eq!(statuses, [200; MAX_CONNECTIONS]);
        drop(held);
        let all = MAX_CONNECTIONS * spans;
        eventually(|| served.recorded.counted() == all).await;
        assert_eq!(served.recorded.drops(), 0);
    }

    #[tokio::test]
    async fn one_instance_holds_only_its_share_of_the_budget() {
        let served = served();
        let decoding = served.receivers.decoding.clone();
        let _held = decoding
            .acquire_many_owned(MAX_DECODING as u32)
            .await
            .unwrap();
        let body = vec![0; MAX_BODY_BYTES];
        let fit = SHARE_BYTES / MAX_BODY_BYTES;
        for _ in 0..fit {
            assert_eq!(export(&served.path, &body).await, 200);
        }
        assert_eq!(export(&served.path, &body).await, 503);
        assert_eq!(served.recorded.drops(), 1);
        let used = BUDGET_BYTES - served.receivers.budget.available_permits();
        assert_eq!(used, fit * MAX_BODY_BYTES);
    }

    #[tokio::test]
    async fn instances_that_declare_or_trickle_take_nothing_from_another() {
        let served = served_with(|receivers| {
            receivers.request_timeout = Duration::from_secs(60);
        });
        // Every connection of three Instances declares the largest body, and
        // none or a byte of it follows.
        let head = head(MAX_BODY_BYTES);
        let mut stalled = Vec::new();
        let mut others = Vec::new();
        for sent in [&b""[..], b"x", b"x"] {
            let socket = served.receivers.bind().unwrap();
            let path = socket.path().to_owned();
            others.push(socket.serve(source()));
            for _ in 0..MAX_CONNECTIONS {
                let mut stream = UnixStream::connect(&path).await.unwrap();
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(sent).await.unwrap();
                stalled.push(stream);
            }
        }
        // The bytes that did arrive are taken.
        let trickled = 2 * MAX_CONNECTIONS;
        eventually(|| served.receivers.budget.available_permits() <= BUDGET_BYTES - trickled).await;
        let (body, spans) = large();
        let statuses = at_once(&served.path, &body, MAX_CONNECTIONS).await;
        assert_eq!(statuses, [200; MAX_CONNECTIONS]);
        let all = MAX_CONNECTIONS * spans;
        eventually(|| served.recorded.counted() == all).await;
        assert_eq!(served.recorded.drops(), 0);
    }

    /// Sends the head of the largest body and `sent` of it, and stops there.
    async fn stall(path: &Path, sent: &[u8]) -> UnixStream {
        let mut stream = UnixStream::connect(path).await.unwrap();
        let head = head(MAX_BODY_BYTES);
        let write = async {
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(sent).await
        };
        // A refusal closes before all is written.
        let _ = tokio::time::timeout(Duration::from_secs(10), write)
            .await
            .expect("the receiver reads or closes");
        stream
    }

    #[tokio::test]
    async fn a_stalled_body_holds_little_more_than_arrived() {
        let served = served();
        let sent = vec![0; 1_600 * 1024];
        let _stalled = stall(&served.path, &sent).await;
        let used = || BUDGET_BYTES - served.receivers.budget.available_permits();
        eventually(|| used() >= sent.len()).await;
        assert!(used() <= sent.len() + GROWTH_BYTES, "{}", used());
    }

    #[tokio::test]
    async fn instances_that_send_and_stall_leave_another_its_batches() {
        let metrics = Metrics::default();
        let mut receivers = Receivers::new(Arc::new(metrics.clone()));
        receivers.request_timeout = Duration::from_secs(60);
        let serve = |app: &str| {
            let socket = receivers.bind().unwrap();
            let path = socket.path().to_owned();
            let source = Source {
                app: app.into(),
                ..source()
            };
            (socket.serve(source), path)
        };
        let hostile = [serve("one"), serve("two"), serve("three")];
        let (_shop, shop) = serve("shop");
        let sent = vec![0; 1_600 * 1024];
        let (body, spans) = large();
        // Under 4 MiB in all, which is what it has while the others hold so much.
        let (rounds, batches) = (3, 3);
        for _ in 0..rounds {
            let mut stalled = Vec::new();
            for (_, path) in &hostile {
                for _ in 0..MAX_CONNECTIONS {
                    stalled.push(stall(path, &sent).await);
                }
            }
            let free = || receivers.budget.available_permits();
            eventually(|| free() <= RESERVE_BYTES + GROWTH_BYTES).await;
            let statuses = at_once(&shop, &body, batches).await;
            assert_eq!(statuses, vec![200; batches]);
            drop(stalled);
            eventually(|| free() == BUDGET_BYTES).await;
        }
        let counted = || {
            let read = metrics.read(crate::lease::now_ms(), "shop", 1, 0, None);
            let points = read.series.values().flatten();
            let count: u64 = points.map(|(_, counts)| u64::from(counts.count)).sum();
            (count, read.dropped)
        };
        let all = (rounds * batches * spans) as u64;
        eventually(|| counted().0 == all).await;
        assert_eq!(counted(), (all, 0));
    }

    #[tokio::test]
    async fn one_apps_hostile_batches_leave_anothers_counts_alone() {
        let metrics = Metrics::default();
        let receivers = Receivers::new(Arc::new(metrics.clone()));
        let serve = |app: &str| {
            let socket = receivers.bind().unwrap();
            let path = socket.path().to_owned();
            let source = Source {
                app: app.into(),
                ..source()
            };
            (socket.serve(source), path)
        };
        let (_hostile, hostile) = serve("hostile");
        let (_shop, shop) = serve("shop");

        // More than its share and its connections, well formed and not.
        let flood = tokio::spawn(async move {
            let junk = vec![0xff; MAX_BODY_BYTES];
            let (large, _) = large();
            for _ in 0..4 {
                at_once(&hostile, &junk, 2 * MAX_CONNECTIONS).await;
                at_once(&hostile, &large, 2 * MAX_CONNECTIONS).await;
            }
        });
        let body = request("shop", &[fetch(&[])]);
        let count = 50;
        for _ in 0..count {
            assert_eq!(export(&shop, &body).await, 200);
        }
        flood.await.unwrap();
        let counted = || {
            let read = metrics.read(crate::lease::now_ms(), "shop", 1, 0, None);
            let points = read.series.values().flatten();
            let count: u64 = points.map(|(_, counts)| u64::from(counts.count)).sum();
            (count, read.dropped)
        };
        eventually(|| counted().0 == count).await;
        assert_eq!(counted(), (count, 0));
    }

    #[tokio::test]
    async fn a_dropped_receiver_takes_what_was_sent_and_removes_the_socket() {
        let served = served();
        let body = request("shop", &[fetch(&[])]);
        // Sent and unanswered, as by a workerd that exits at once.
        let mut stream = UnixStream::connect(&served.path).await.unwrap();
        stream.write_all(head(body.len()).as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        drop(served.receiver);
        eventually(|| served.recorded.counted() == 1).await;
        let directory = served.path.parent().unwrap();
        eventually(|| !directory.exists()).await;
    }

    #[tokio::test]
    async fn reports_a_full_export_queue() {
        let served = served();
        served.receiver.exporter_dropped()();
        assert_eq!(*served.recorded.exporter.lock().unwrap(), 1);
    }
}
