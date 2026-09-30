//! A TCP proxy in front of MinIO that a test can stall, so every storage
//! request made through it hangs, as against an unresponsive bucket.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::Harness;

pub struct Proxy {
    /// The endpoint to give organismd instead of MinIO's.
    pub endpoint: String,
    stalled: Arc<AtomicBool>,
    /// Holds only the requests that mention these bytes, such as one key.
    held: Held,
    /// Answers the requests that mention these bytes with a 403.
    refused: Held,
}

type Held = Arc<Mutex<Option<Vec<u8>>>>;

impl Harness {
    /// Starts a proxy to MinIO that forwards until stalled.
    pub fn proxy(&self) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the proxy");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let upstream = self
            .minio
            .endpoint
            .strip_prefix("http://")
            .expect("MinIO serves plain HTTP")
            .to_string();
        let stalled = Arc::new(AtomicBool::new(false));
        let held = Held::default();
        let refused = Held::default();
        let (state, holding, refusing) = (stalled.clone(), held.clone(), refused.clone());
        thread::spawn(move || {
            for client in listener.incoming().map_while(Result::ok) {
                let upstream = upstream.clone();
                let stalled = state.clone();
                let held = holding.clone();
                let refused = refusing.clone();
                thread::spawn(move || relay(client, &upstream, stalled, held, refused));
            }
        });
        Proxy {
            endpoint,
            stalled,
            held,
            refused,
        }
    }
}

impl Proxy {
    /// Holds every request from now on. Nothing held ever reaches MinIO:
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
        *self.held.lock().unwrap() = Some(needle.as_bytes().to_vec());
    }

    pub fn release_held(&self) {
        *self.held.lock().unwrap() = None;
    }

    /// Answers every request whose bytes contain `needle` with a 403, as a
    /// bucket that refuses writes to one object; `None` stops refusing.
    pub fn refuse_matching(&self, needle: Option<&str>) {
        *self.refused.lock().unwrap() = needle.map(|needle| needle.as_bytes().to_vec());
    }
}

fn relay(client: TcpStream, upstream: &str, stalled: Arc<AtomicBool>, held: Held, refused: Held) {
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
    let reverse = {
        let stalled = stalled.clone();
        let ends = [client.try_clone().unwrap(), server.try_clone().unwrap()];
        thread::spawn(move || pump(server_in, client, &stalled, None, &ends))
    };
    pump(client_in, server, &stalled, Some((&held, &refused)), &ends);
    let _ = reverse.join();
}

/// Copies `from` to `to` until either end closes. A chunk read while stalled
/// is dropped and both connections closed once the stall ends.
/// A request chunk that matches `held` is dropped the same way, once the
/// hold is released.
fn pump(
    mut from: TcpStream,
    mut to: TcpStream,
    stalled: &AtomicBool,
    requests: Option<(&Held, &Held)>,
    ends: &[TcpStream; 2],
) {
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if stalled.load(Ordering::SeqCst) {
            wait_while_stalled(stalled);
            break;
        }
        if let Some((_, refused)) = requests
            && matches(refused, &buffer[..read])
        {
            let body = "<Error><Code>AccessDenied</Code><Message>refused by the test proxy</Message></Error>";
            let mut client = &ends[0];
            let _ = write!(
                client,
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            break;
        }
        if let Some((held, _)) = requests
            && matches(held, &buffer[..read])
        {
            while matches(held, &buffer[..read]) {
                thread::sleep(Duration::from_millis(50));
            }
            break;
        }
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    for end in ends {
        let _ = end.shutdown(Shutdown::Both);
    }
}

fn matches(held: &Held, chunk: &[u8]) -> bool {
    held.lock().unwrap().as_ref().is_some_and(|needle| {
        chunk
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
    })
}

fn wait_while_stalled(stalled: &AtomicBool) {
    while stalled.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
    }
}
