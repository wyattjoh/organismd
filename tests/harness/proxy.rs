//! A TCP proxy in front of SeaweedFS that a test can stall, so every storage
//! request made through it hangs, as against an unresponsive bucket.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::Harness;

pub struct Proxy {
    /// The endpoint to give organismd instead of SeaweedFS's.
    pub endpoint: String,
    stalled: Arc<AtomicBool>,
    /// Holds only the requests that mention these bytes, such as one key.
    held: Held,
    /// Answers the requests that mention these bytes with a 403.
    refused: Held,
    /// Holds a response after its matching request reached SeaweedFS.
    response: Held,
    /// Optional response delay and request count for storage-latency benchmarks,
    /// and the write to cut the store off at.
    metrics: Arc<Metrics>,
}

#[derive(Default)]
struct Metrics {
    delay_ms: AtomicUsize,
    requests: AtomicUsize,
    responses: AtomicUsize,
    /// The first line of every request.
    lines: Mutex<Vec<String>>,
    writes: Writes,
}

/// Where [`Proxy::cut_writes`] drops the connection of the write it cuts at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Before the store sees the write.
    BeforeStore,
    /// After the store answered, before organismd sees the answer.
    AfterStore,
}

/// organismd's own writes to some keys, and the one to cut at.
#[derive(Default)]
struct Writes {
    /// What the paths to count contain; none counts nothing.
    paths: Mutex<Vec<String>>,
    seen: AtomicUsize,
    /// The write to cut at, from 1; 0 never cuts.
    at: AtomicUsize,
    after_store: AtomicBool,
    cut: AtomicBool,
}

impl Writes {
    /// Counts `chunk` when it starts one of the writes, and says where to cut
    /// it, if at all. An Instance's writes don't count: only organismd's
    /// client names itself `object_store`. A bulk delete names its keys in
    /// its body, which may come in a later chunk, so each one counts.
    fn take(&self, chunk: &[u8]) -> Option<Cut> {
        let line = chunk.split(|byte| *byte == b'\r').next()?;
        let line = std::str::from_utf8(line).ok()?;
        let (method, path) = line.split_once(' ')?;
        let paths = self.paths.lock().unwrap();
        let counted = match method {
            "PUT" | "DELETE" => paths.iter().any(|part| path.contains(part)),
            "POST" => {
                paths.iter().any(|part| path.contains(part))
                    || (!paths.is_empty() && path.contains("?delete"))
            }
            _ => false,
        };
        let client = b"object_store/";
        if !counted || !chunk.windows(client.len()).any(|window| window == client) {
            return None;
        }
        let seen = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        let at = self.at.load(Ordering::SeqCst);
        if at == 0 || seen < at {
            None
        } else if seen == at && self.after_store.load(Ordering::SeqCst) {
            Some(Cut::AfterStore)
        } else {
            Some(Cut::BeforeStore)
        }
    }
}

#[derive(Clone, Default)]
struct Held {
    needle: Arc<Mutex<Option<Vec<u8>>>>,
    /// A second needle, matched as an alternative to `needle`.
    also: Arc<Mutex<Option<Vec<u8>>>>,
    /// Holds only the first request that matches, letting later ones by.
    first_only: Arc<AtomicBool>,
    /// Matching requests to let through before applying the rule.
    skip: Arc<AtomicUsize>,
    /// Matching requests seen since the rule was last configured.
    matched: Arc<AtomicUsize>,
    /// A synthetic response to send instead of the default 403.
    reply: Arc<Mutex<Option<String>>>,
    /// How many requests are being held right now.
    holding: Arc<AtomicUsize>,
    /// Counts releases; a held request waits for the next.
    released: Arc<AtomicUsize>,
    /// Sends held requests on to SeaweedFS once released, instead of dropping
    /// them.
    forward: Arc<AtomicBool>,
    /// Responses received from SeaweedFS for requests forwarded after a hold.
    answered: Arc<AtomicUsize>,
}

impl Harness {
    /// Starts a proxy to SeaweedFS that forwards until stalled.
    pub fn proxy(&self) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let upstream = self
            .store
            .endpoint
            .strip_prefix("http://")
            .expect("SeaweedFS serves plain HTTP")
            .to_string();
        let stalled = Arc::new(AtomicBool::new(false));
        let held = Held::default();
        let refused = Held::default();
        let response = Held::default();
        let metrics = Arc::new(Metrics::default());
        let (state, holding, refusing, answering) = (
            stalled.clone(),
            held.clone(),
            refused.clone(),
            response.clone(),
        );
        let counters = metrics.clone();
        thread::spawn(move || {
            for client in listener.incoming().map_while(Result::ok) {
                let upstream = upstream.clone();
                let stalled = state.clone();
                let held = holding.clone();
                let refused = refusing.clone();
                let response = answering.clone();
                let metrics = counters.clone();
                thread::spawn(move || {
                    relay(client, &upstream, stalled, held, refused, response, metrics)
                });
            }
        });
        Proxy {
            endpoint,
            stalled,
            held,
            refused,
            response,
            metrics,
        }
    }
}

impl Proxy {
    /// Delay each upstream response's first bytes, including errors, without
    /// delaying the request or every TCP chunk of a streaming response.
    pub fn response_delay(&self, delay: Duration) {
        self.metrics.delay_ms.store(
            usize::try_from(delay.as_millis()).expect("delay fits usize"),
            Ordering::SeqCst,
        );
    }

    /// Counts organismd's writes (PUT, POST, DELETE) to paths containing one of
    /// `paths`, from now on, and drops the connection of the `at`-th at
    /// `cut`. Later ones are dropped before the store sees them, so the store
    /// keeps what a crash at that write would leave. An `at` of 0 only counts.
    pub fn cut_writes(&self, paths: &[&str], at: usize, cut: Cut) {
        let writes = &self.metrics.writes;
        let mut counted = writes.paths.lock().unwrap();
        writes.seen.store(0, Ordering::SeqCst);
        writes.at.store(at, Ordering::SeqCst);
        let after = cut == Cut::AfterStore;
        writes.after_store.store(after, Ordering::SeqCst);
        writes.cut.store(false, Ordering::SeqCst);
        *counted = paths.iter().map(|path| path.to_string()).collect();
    }

    /// The writes counted since [`Proxy::cut_writes`].
    pub fn writes(&self) -> usize {
        self.metrics.writes.seen.load(Ordering::SeqCst)
    }

    /// Whether the write to cut at has been cut.
    pub fn cut(&self) -> bool {
        self.metrics.writes.cut.load(Ordering::SeqCst)
    }

    /// Cumulative upstream HTTP requests. Subtract snapshots around one API
    /// call; background Bucket-lease traffic may add requests to that delta.
    pub fn requests(&self) -> usize {
        self.metrics.requests.load(Ordering::SeqCst)
    }

    /// How many requests so far have a first line, such as
    /// `GET /<bucket>/<key> HTTP/1.1`, that `counts`.
    pub fn requests_like(&self, counts: impl Fn(&str) -> bool) -> usize {
        self.lines().iter().filter(|line| counts(line)).count()
    }

    /// The first line of every request so far, for counts of several kinds at
    /// one moment.
    pub fn lines(&self) -> Vec<String> {
        self.metrics.lines.lock().unwrap().clone()
    }

    pub fn responses(&self) -> usize {
        self.metrics.responses.load(Ordering::SeqCst)
    }

    /// Holds every request from now on. Nothing held ever reaches SeaweedFS:
    /// once resumed, the connections that carried held requests are closed.
    pub fn stall(&self) {
        self.stalled.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.stalled.store(false, Ordering::SeqCst);
    }

    /// Holds, as [`Proxy::stall`] does, only the requests whose bytes contain
    /// `needle`, such as the key of one object; every other request goes
    /// through.
    pub fn hold_matching(&self, needle: &str) {
        self.hold(needle, false);
    }

    /// Holds, as [`Proxy::hold_matching`] does, only the first request that
    /// contains `needle`.
    pub fn hold_first_matching(&self, needle: &str) {
        self.hold(needle, true);
    }

    fn hold(&self, needle: &str, first_only: bool) {
        self.held.forward.store(false, Ordering::SeqCst);
        self.held.first_only.store(first_only, Ordering::SeqCst);
        *self.held.needle.lock().unwrap() = Some(needle.as_bytes().to_vec());
    }

    /// Stops holding, and drops every held request without it reaching
    /// SeaweedFS.
    pub fn release_held(&self) {
        *self.held.needle.lock().unwrap() = None;
        self.held.released.fetch_add(1, Ordering::SeqCst);
    }

    /// Stops holding, and sends every held request on to SeaweedFS late, as a
    /// request the client gave up on can still arrive.
    pub fn forward_held(&self) {
        self.held.forward.store(true, Ordering::SeqCst);
        self.release_held();
    }

    /// Whether a request is being held now.
    pub fn holding(&self) -> bool {
        self.held.holding.load(Ordering::SeqCst) > 0
    }

    /// Holds the first reply to a request mentioning `needle`, after SeaweedFS
    /// processes the request. Dropping it simulates a committed write whose
    /// caller cannot know whether it landed.
    pub fn hold_first_response_matching(&self, needle: &str) {
        self.response.forward.store(false, Ordering::SeqCst);
        *self.response.needle.lock().unwrap() = Some(needle.as_bytes().to_vec());
    }

    pub fn holding_response(&self) -> bool {
        self.response.holding.load(Ordering::SeqCst) > 0
    }

    pub fn drop_held_response(&self) {
        self.release_response(false);
    }

    /// Sends the held reply to its caller, which can now observe the write.
    pub fn forward_held_response(&self) {
        self.release_response(true);
    }

    fn release_response(&self, forward: bool) {
        self.response.forward.store(forward, Ordering::SeqCst);
        *self.response.needle.lock().unwrap() = None;
        self.response.released.fetch_add(1, Ordering::SeqCst);
    }

    pub fn forwarded_answers(&self) -> usize {
        self.held.answered.load(Ordering::SeqCst)
    }

    /// Answers every request whose bytes contain `needle` with a 403, as a
    /// bucket that refuses writes to one object; `None` stops refusing.
    pub fn refuse_matching(&self, needle: Option<&str>) {
        self.refused.first_only.store(false, Ordering::SeqCst);
        self.refused.skip.store(0, Ordering::SeqCst);
        self.refused.matched.store(0, Ordering::SeqCst);
        *self.refused.reply.lock().unwrap() = None;
        *self.refused.needle.lock().unwrap() = needle.map(|needle| needle.as_bytes().to_vec());
        *self.refused.also.lock().unwrap() = None;
    }

    /// [`Self::refuse_matching`] for requests containing either needle.
    pub fn refuse_matching_either(&self, first: &str, second: &str) {
        self.refuse_matching(Some(first));
        *self.refused.also.lock().unwrap() = Some(second.as_bytes().to_vec());
    }

    /// Lets `skip` matching requests through, then refuses the next one.
    pub fn refuse_after_matching(&self, needle: &str, skip: usize) {
        self.refused.first_only.store(true, Ordering::SeqCst);
        self.refused.skip.store(skip, Ordering::SeqCst);
        self.refused.matched.store(0, Ordering::SeqCst);
        *self.refused.reply.lock().unwrap() = None;
        *self.refused.needle.lock().unwrap() = Some(needle.as_bytes().to_vec());
    }

    /// Replaces one LIST response after `skip` real requests, to simulate a
    /// stale page or a store that incorrectly returns an empty listing.
    pub fn reply_after_matching(&self, needle: &str, skip: usize, xml: &str) {
        self.refuse_after_matching(needle, skip);
        *self.refused.reply.lock().unwrap() = Some(xml.to_string());
    }

    /// Answers every request whose bytes contain either needle with `xml`, so
    /// the store never sees them; `refuse_matching(None)` stops.
    pub fn reply_to_matching_either(&self, first: &str, second: &str, xml: &str) {
        self.refuse_matching_either(first, second);
        *self.refused.reply.lock().unwrap() = Some(xml.to_string());
    }

    /// Refuses one matching request and permits the following repair write.
    pub fn refuse_first_matching(&self, needle: &str) {
        self.refuse_after_matching(needle, 0);
    }

    /// Matching requests observed by the current refusal/reply rule.
    pub fn refused_matches(&self) -> usize {
        self.refused.matched.load(Ordering::SeqCst)
    }
}

fn relay(
    client: TcpStream,
    upstream: &str,
    stalled: Arc<AtomicBool>,
    held: Held,
    refused: Held,
    response: Held,
    metrics: Arc<Metrics>,
) {
    if stalled.load(Ordering::SeqCst) {
        wait_while_stalled(&stalled);
        let _ = client.shutdown(Shutdown::Both);
        return;
    }
    let Ok(server) = TcpStream::connect(upstream) else {
        return;
    };
    let (client_in, server_in) = (client.try_clone().unwrap(), server.try_clone().unwrap());
    let ends = [client.try_clone().unwrap(), server.try_clone().unwrap()];
    let targeted = Arc::new(AtomicBool::new(false));
    let forwarded = Arc::new(AtomicBool::new(false));
    let cutting = Arc::new(AtomicBool::new(false));
    let reverse = {
        let stalled = stalled.clone();
        let ends = [client.try_clone().unwrap(), server.try_clone().unwrap()];
        let response = response.clone();
        let targeted = targeted.clone();
        let forwarded = forwarded.clone();
        let cutting = cutting.clone();
        let held = held.clone();
        let metrics = metrics.clone();
        thread::spawn(move || {
            pump(
                server_in,
                client,
                &stalled,
                None,
                Some((&response, &targeted)),
                &ends,
                Some((&forwarded, &held, &metrics)),
                &cutting,
            )
        })
    };
    pump(
        client_in,
        server,
        &stalled,
        Some((&held, &refused)),
        Some((&response, &targeted)),
        &ends,
        Some((&forwarded, &held, &metrics)),
        &cutting,
    );
    let _ = reverse.join();
}

/// The request lines that `read` completes, without their line ends.
/// `unfinished` holds a connection's last line from one read to the next. One
/// may follow the body of the request before it on the same line.
fn request_lines(unfinished: &mut Vec<u8>, read: &[u8]) -> Vec<String> {
    unfinished.extend_from_slice(read);
    let end = unfinished.iter().rposition(|byte| *byte == b'\n');
    let whole: Vec<u8> = unfinished.drain(..end.map_or(0, |end| end + 1)).collect();
    // No longer than a body without a line end needs.
    let excess = unfinished.len().saturating_sub(16 * 1024);
    unfinished.drain(..excess);
    (whole.split(|byte| *byte == b'\n'))
        .filter_map(|line| {
            let line = line.strip_suffix(b" HTTP/1.1\r")?;
            let starts = [
                b"GET /".as_slice(),
                b"HEAD /",
                b"PUT /",
                b"POST /",
                b"DELETE /",
            ]
            .into_iter()
            .filter_map(|method| line.windows(method.len()).rposition(|at| at == method));
            let line = String::from_utf8_lossy(&line[starts.max()?..]);
            Some(format!("{line} HTTP/1.1"))
        })
        .collect()
}

/// Copies `from` to `to` until either end closes. A chunk read while stalled
/// is dropped and both connections closed once the stall ends.
/// A request chunk that matches `held` is dropped the same way once the hold
/// is released, or sent on if it is forwarded, leaving the connection open
/// for SeaweedFS to answer even if the client has gone.
/// `cutting` marks a connection whose next answer is dropped with it.
#[allow(clippy::too_many_arguments)]
fn pump(
    mut from: TcpStream,
    mut to: TcpStream,
    stalled: &AtomicBool,
    requests: Option<(&Held, &Held)>,
    response: Option<(&Held, &AtomicBool)>,
    ends: &[TcpStream; 2],
    forwarded_response: Option<(&AtomicBool, &Held, &Metrics)>,
    cutting: &AtomicBool,
) {
    let metrics = forwarded_response
        .expect("relay tracks forwarded responses")
        .2;
    let mut buffer = [0; 64 * 1024];
    let mut unfinished = Vec::new();
    let mut forwarded = false;
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if stalled.load(Ordering::SeqCst) {
            wait_while_stalled(stalled);
            break;
        }
        if requests.is_some() {
            for line in request_lines(&mut unfinished, &buffer[..read]) {
                metrics.requests.fetch_add(1, Ordering::SeqCst);
                metrics.lines.lock().unwrap().push(line);
            }
        }
        if requests.is_some() {
            match metrics.writes.take(&buffer[..read]) {
                Some(Cut::BeforeStore) => {
                    // A later write than the one whose answer is awaited
                    // isn't the cut.
                    if !metrics.writes.after_store.load(Ordering::SeqCst) {
                        metrics.writes.cut.store(true, Ordering::SeqCst);
                    }
                    break;
                }
                Some(Cut::AfterStore) => cutting.store(true, Ordering::SeqCst),
                None => {}
            }
        } else if cutting.load(Ordering::SeqCst) {
            metrics.writes.cut.store(true, Ordering::SeqCst);
            break;
        }
        // Count/delay every HTTP response, not just the first response on a
        // keep-alive TCP connection. SeaweedFS and object_store use HTTP/1.1.
        if requests.is_none() && buffer[..read].starts_with(b"HTTP/1.") {
            metrics.responses.fetch_add(1, Ordering::SeqCst);
            let delay = metrics.delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay as u64));
            }
        }
        if let Some((response, targeted)) = response {
            if requests.is_some() && matches(response, &buffer[..read]) {
                targeted.store(true, Ordering::SeqCst);
                *response.needle.lock().unwrap() = None;
            } else if requests.is_none() && targeted.load(Ordering::SeqCst) {
                let released = response.released.load(Ordering::SeqCst);
                response.holding.fetch_add(1, Ordering::SeqCst);
                while response.released.load(Ordering::SeqCst) == released {
                    thread::sleep(Duration::from_millis(50));
                }
                response.holding.fetch_sub(1, Ordering::SeqCst);
                if !response.forward.load(Ordering::SeqCst) {
                    break;
                }
                targeted.store(false, Ordering::SeqCst);
            }
        }
        if let Some((_, refused)) = requests
            && matches(refused, &buffer[..read])
            && !take_skip(&refused.skip)
        {
            if refused.first_only.load(Ordering::SeqCst) {
                *refused.needle.lock().unwrap() = None;
            }
            let mut client = &ends[0];
            if let Some(xml) = refused.reply.lock().unwrap().as_ref() {
                let _ = write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                );
            } else {
                let body = "<Error><Code>AccessDenied</Code><Message>refused by the test proxy</Message></Error>";
                let _ = write!(
                    client,
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            break;
        }
        if let Some((held, _)) = requests
            && matches(held, &buffer[..read])
        {
            let released = held.released.load(Ordering::SeqCst);
            if held.first_only.load(Ordering::SeqCst) {
                *held.needle.lock().unwrap() = None;
            }
            held.holding.fetch_add(1, Ordering::SeqCst);
            while held.released.load(Ordering::SeqCst) == released {
                thread::sleep(Duration::from_millis(50));
            }
            held.holding.fetch_sub(1, Ordering::SeqCst);
            if !held.forward.load(Ordering::SeqCst) {
                break;
            }
            forwarded = true;
        }
        if let Some((forwarded_request, held, _)) = forwarded_response {
            if requests.is_none() && forwarded_request.swap(false, Ordering::SeqCst) {
                held.answered.fetch_add(1, Ordering::SeqCst);
            }
            if requests.is_some() && forwarded {
                forwarded_request.store(true, Ordering::SeqCst);
            }
        }
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    // The other direction closes both once SeaweedFS has answered.
    if forwarded {
        return;
    }
    for end in ends {
        let _ = end.shutdown(Shutdown::Both);
    }
}

fn matches(held: &Held, chunk: &[u8]) -> bool {
    let contains = |needle: &Option<Vec<u8>>| {
        needle.as_ref().is_some_and(|needle| {
            chunk
                .windows(needle.len())
                .any(|window| window == needle.as_slice())
        })
    };
    let matched = contains(&held.needle.lock().unwrap()) || contains(&held.also.lock().unwrap());
    if matched {
        held.matched.fetch_add(1, Ordering::SeqCst);
    }
    matched
}

fn wait_while_stalled(stalled: &AtomicBool) {
    while stalled.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Takes one of the requests a refusal lets through first, if any are left.
/// A compare-exchange loop rather than `fetch_update`, which newer Rust
/// deprecates for `try_update`, so the harness builds on either.
fn take_skip(skip: &AtomicUsize) -> bool {
    let mut left = skip.load(Ordering::SeqCst);
    while left > 0 {
        match skip.compare_exchange_weak(left, left - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => left = actual,
        }
    }
    false
}
