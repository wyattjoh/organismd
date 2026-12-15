//! Loopback-only fault relay for conditional PUTs to the fixture.
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

pub const ENDPOINT: &str = "http://127.0.0.1:30566";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Refuse,
    LoseResponse,
    CompetingOwner,
}

#[derive(Default)]
struct Signals {
    conditional: AtomicBool,
    paused: Notify,
    resume: Notify,
}

pub struct Relay {
    task: JoinHandle<()>,
    signals: Arc<Signals>,
}

impl Relay {
    pub async fn start(key: String, fault: Fault) -> Self {
        Self::start_with(key, fault, "if-none-match: *".to_owned()).await
    }

    pub async fn start_update(key: String, fault: Fault, etag: &str) -> Self {
        Self::start_with(key, fault, format!("if-match: {etag}")).await
    }

    async fn start_with(key: String, fault: Fault, expected: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:30566").await.unwrap();
        let signals = Arc::new(Signals::default());
        let seen = signals.clone();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    client = listener.accept() => {
                        let (client, _) = client.unwrap();
                        let key = key.clone();
                        let seen = seen.clone();
                        let expected = expected.clone();
                        clients.spawn(async move {
                            let _ = timeout(Duration::from_secs(120), forward(client, &key, &seen, fault, &expected)).await;
                        });
                    }
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        Self { task, signals }
    }

    pub async fn wait_until_paused(&self) {
        timeout(Duration::from_secs(90), self.signals.paused.notified())
            .await
            .expect("conditional PUT did not reach the relay");
    }

    pub fn resume(&self) {
        self.signals.resume.notify_one();
    }

    pub fn assert_intercepted(&self) {
        assert!(
            self.signals.conditional.load(Ordering::SeqCst),
            "the fixture did not interrupt the expected conditional PUT"
        );
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn forward(
    client: TcpStream,
    key: &str,
    signals: &Signals,
    fault: Fault,
    expected: &str,
) -> io::Result<()> {
    let mut client = BufReader::new(client);
    let mut headers = String::new();
    client.read_line(&mut headers).await?;
    let target = headers
        .lines()
        .next()
        .is_some_and(|line| line == format!("PUT /{key} HTTP/1.1"));
    let mut conditional = false;
    loop {
        let mut line = String::new();
        if client.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line == "\r\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        conditional |= line.trim_end().eq_ignore_ascii_case(expected);
        if !lower.starts_with("connection:") {
            headers.push_str(&line);
        }
    }
    headers.push_str("Connection: close\r\n\r\n");
    if target && fault == Fault::Refuse {
        signals.conditional.store(conditional, Ordering::SeqCst);
        client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }
    if target && fault == Fault::CompetingOwner && !signals.conditional.load(Ordering::SeqCst) {
        signals.conditional.store(conditional, Ordering::SeqCst);
        signals.paused.notify_one();
        signals.resume.notified().await;
    }
    let mut backend = TcpStream::connect("127.0.0.1:31660").await?;
    backend.write_all(headers.as_bytes()).await?;
    if !target || fault != Fault::LoseResponse || signals.conditional.load(Ordering::SeqCst) {
        tokio::io::copy_bidirectional(&mut client, &mut backend).await?;
        return Ok(());
    }
    // This PUT has a small fixed body. Once the real SeaweedFS returns success,
    // drop the response before the migration client receives any of it.
    let mut status = String::new();
    let (mut client_read, _) = tokio::io::split(client);
    let (backend_read, mut backend_write) = tokio::io::split(backend);
    let mut backend_read = BufReader::new(backend_read);
    tokio::select! {
        result = backend_read.read_line(&mut status) => { result?; }
        result = tokio::io::copy(&mut client_read, &mut backend_write) => { result?; }
    }
    if status.starts_with("HTTP/1.1 200 ") && conditional {
        signals.conditional.store(true, Ordering::SeqCst);
    }
    Ok(())
}
