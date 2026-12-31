//! The bounds on reads whose answers are large: how many are answered at once,
//! and how long an answer may take to send. Each holds a copy of its figures
//! and then a body, so a caller that reads slowly, or not at all, must not
//! keep either.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::http::header;
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many reads are answered at once, over every caller. One caller has one
/// of them at most, so it can't keep the others waiting.
const AT_ONCE: usize = 2;

/// How long a read waits for its place before it is refused.
const WAIT: Duration = Duration::from_secs(10);

/// How long a body has to be sent before it is dropped.
const SEND: Duration = Duration::from_secs(30);

/// How much of a body is handed to the connection at a time, copied out so the
/// connection never keeps the whole of it alive.
const PIECE_BYTES: usize = 32 * 1024;

/// Who a request's reads are counted against, set where it is authenticated:
/// its bearer token's hash, or nothing for the Unix socket, whose callers are
/// one. Never a header the listener didn't check.
#[derive(Clone, Default)]
pub struct Caller(pub String);

/// Ends a body's deadline task with it.
struct Timer(tokio::task::AbortHandle);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The places reads are answered in. Clones share them.
#[derive(Clone)]
pub struct Reads {
    all: Arc<Semaphore>,
    /// Each caller's own one place, while it holds or waits for it.
    callers: Arc<Mutex<BTreeMap<String, Weak<Semaphore>>>>,
    wait: Duration,
    send: Duration,
}

/// One read's place, freed when dropped.
pub struct Place {
    _own: OwnedSemaphorePermit,
    _one: OwnedSemaphorePermit,
}

/// A body still to be sent, and the place it holds.
type Unsent = Arc<Mutex<Option<(Vec<u8>, Place)>>>;

impl Default for Reads {
    fn default() -> Self {
        Self::new(WAIT, SEND)
    }
}

impl Reads {
    fn new(wait: Duration, send: Duration) -> Self {
        Self {
            all: Arc::new(Semaphore::new(AT_ONCE)),
            callers: Arc::default(),
            wait,
            send,
        }
    }

    /// A place for `caller`, or `None` if none came free in time.
    pub async fn place(&self, Caller(caller): Caller) -> Option<Place> {
        let own = {
            let mut callers = self.callers.lock().unwrap();
            callers.retain(|_, own| own.strong_count() > 0);
            let known = callers.get(&caller).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let own = Arc::new(Semaphore::new(1));
                callers.insert(caller, Arc::downgrade(&own));
                own
            })
        };
        let taken = async {
            // Its own first, so its other reads don't queue for everyone's.
            let own = own.acquire_owned().await;
            let one = self.all.clone().acquire_owned().await;
            Place {
                _own: own.expect("the semaphore is never closed"),
                _one: one.expect("the semaphore is never closed"),
            }
        };
        tokio::time::timeout(self.wait, taken).await.ok()
    }

    /// `body`, holding `place` until it is sent or dropped. Past the
    /// deadline both are dropped, whether or not the connection is asking for
    /// more, and the answer ends short of its stated length, as an error.
    pub fn send(&self, body: Vec<u8>, place: Place) -> Response {
        let length = body.len();
        let unsent: Unsent = Arc::new(Mutex::new(Some((body, place))));
        // A task of its own: a connection whose caller reads nothing doesn't
        // poll the body.
        let (held, deadline) = (Arc::downgrade(&unsent), self.send);
        // Ended with the body, so none waits out a deadline it can't use.
        let task = tokio::spawn(async move {
            tokio::time::sleep(deadline).await;
            if let Some(unsent) = held.upgrade() {
                unsent.lock().unwrap().take();
            }
        });
        let timer = Timer(task.abort_handle());
        let pieces =
            futures::stream::unfold((unsent, 0, timer), |(unsent, sent, timer)| async move {
                let piece = match &*unsent.lock().unwrap() {
                    Some((body, _)) if sent == body.len() => return None,
                    Some((body, _)) => {
                        let end = body.len().min(sent + PIECE_BYTES);
                        Ok(Bytes::copy_from_slice(&body[sent..end]))
                    }
                    None => Err(io::Error::from(io::ErrorKind::TimedOut)),
                };
                let sent = sent + piece.as_ref().map_or(0, Bytes::len);
                Some((piece, (unsent, sent, timer)))
            });
        let headers = [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::CONTENT_LENGTH, length.to_string()),
        ];
        (headers, Body::from_stream(pieces)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Extension, Router};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// Far more than a socket's buffers take, so it can't all be sent to a
    /// caller that reads nothing.
    const BODY_BYTES: usize = 32 * 1024 * 1024;

    async fn answer(State(reads): State<Reads>, Path(caller): Path<String>) -> Response {
        match reads.place(Caller(caller)).await {
            Some(place) => reads.send(vec![b' '; BODY_BYTES], place),
            None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }

    async fn serve(wait: Duration, send: Duration) -> std::net::SocketAddr {
        let router = Router::new()
            .route("/{caller}", get(answer))
            .with_state(Reads::new(wait, send));
        listen(router).await
    }

    async fn listen(router: Router) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        address
    }

    /// Asks as `caller` and reads the status alone, leaving the rest unread.
    async fn ask(address: std::net::SocketAddr, caller: &str) -> (TcpStream, u16) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!("GET /{caller} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut status = [0; 12];
        stream.read_exact(&mut status).await.unwrap();
        let status = std::str::from_utf8(&status[9..]).unwrap().parse().unwrap();
        (stream, status)
    }

    /// How many bytes of body the answer still to be read holds.
    async fn rest(mut stream: TcpStream) -> usize {
        let mut rest = Vec::new();
        // A cut answer may end in a reset rather than a close.
        let _ = stream.read_to_end(&mut rest).await;
        let head = rest.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
        rest.len() - head - 4
    }

    #[tokio::test]
    async fn the_socket_takes_no_callers_word_for_who_it_is() {
        let router = Router::new().route(
            "/",
            get(|Extension(Caller(caller)): Extension<Caller>| async { caller }),
        );
        let address = listen(super::super::local(router)).await;
        for token in ["one", "two"] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let request = format!(
                "GET / HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            assert_eq!(rest(stream).await, 0, "{token}");
        }
    }

    #[tokio::test]
    async fn unsent_bodies_keep_their_places_and_one_caller_has_one() {
        let address = serve(Duration::from_millis(200), Duration::from_secs(60)).await;
        let (first, status) = ask(address, "a").await;
        assert_eq!(status, 200);
        assert_eq!(ask(address, "a").await.1, 503, "a second place for a");
        let (_second, status) = ask(address, "b").await;
        assert_eq!(status, 200);
        assert_eq!(ask(address, "c").await.1, 503, "a third place");
        assert_eq!(rest(first).await, BODY_BYTES);
        assert_eq!(ask(address, "c").await.1, 200, "a sent body's place");
    }

    #[tokio::test]
    async fn a_caller_that_stops_reading_loses_its_place_at_the_deadline() {
        let deadline = Duration::from_secs(1);
        let address = serve(Duration::from_secs(20), deadline).await;
        let asked = Instant::now();
        let (stalled, _) = ask(address, "a").await;
        let (_also, _) = ask(address, "b").await;
        let (_, status) = ask(address, "c").await;
        assert_eq!(status, 200);
        assert!(asked.elapsed() >= deadline, "{:?}", asked.elapsed());
        let read = rest(stalled).await;
        assert!(read < BODY_BYTES, "a cut answer of {read} bytes");
    }

    #[tokio::test]
    async fn a_caller_that_leaves_frees_its_place_at_once() {
        let address = serve(Duration::from_secs(20), Duration::from_secs(60)).await;
        let (first, _) = ask(address, "a").await;
        let (_second, _) = ask(address, "b").await;
        let left = Instant::now();
        drop(first);
        assert_eq!(ask(address, "c").await.1, 200);
        assert!(
            left.elapsed() < Duration::from_secs(10),
            "{:?}",
            left.elapsed()
        );
    }
}
