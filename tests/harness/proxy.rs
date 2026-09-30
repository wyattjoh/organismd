//! A TCP proxy in front of MinIO that a test can stall, so every storage
//! request made through it hangs, as against an unresponsive bucket.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use super::Harness;

pub struct Proxy {
    /// The endpoint to give organismd instead of MinIO's.
    pub endpoint: String,
    stalled: Arc<AtomicBool>,
}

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
        let state = stalled.clone();
        thread::spawn(move || {
            for client in listener.incoming().map_while(Result::ok) {
                let upstream = upstream.clone();
                let stalled = state.clone();
                thread::spawn(move || relay(client, &upstream, stalled));
            }
        });
        Proxy { endpoint, stalled }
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
}

fn relay(client: TcpStream, upstream: &str, stalled: Arc<AtomicBool>) {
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
        thread::spawn(move || pump(server_in, client, &stalled, &ends))
    };
    pump(client_in, server, &stalled, &ends);
    let _ = reverse.join();
}

/// Copies `from` to `to` until either end closes. A chunk read while stalled
/// is dropped and both connections closed once the stall ends.
fn pump(mut from: TcpStream, mut to: TcpStream, stalled: &AtomicBool, ends: &[TcpStream; 2]) {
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
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    for end in ends {
        let _ = end.shutdown(Shutdown::Both);
    }
}

fn wait_while_stalled(stalled: &AtomicBool) {
    while stalled.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
    }
}
