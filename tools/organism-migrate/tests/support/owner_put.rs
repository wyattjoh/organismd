//! Loopback-only fault relay for conditional ownership PUTs to the fixture.
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

pub const ENDPOINT: &str = "http://127.0.0.1:30566";

pub struct Relay {
    task: JoinHandle<()>,
    intercepted: Arc<AtomicBool>,
}

impl Relay {
    pub async fn start(key: String, lose_response: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:30566").await.unwrap();
        let intercepted = Arc::new(AtomicBool::new(false));
        let seen = intercepted.clone();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    client = listener.accept() => {
                        let (client, _) = client.unwrap();
                        let key = key.clone();
                        let seen = seen.clone();
                        clients.spawn(async move {
                            let _ = timeout(Duration::from_secs(12), forward(client, &key, &seen, lose_response)).await;
                        });
                    }
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        Self { task, intercepted }
    }

    pub fn assert_intercepted(&self) {
        assert!(
            self.intercepted.load(Ordering::SeqCst),
            "the fixture did not interrupt a create-only owner PUT"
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
    seen: &AtomicBool,
    lose_response: bool,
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
        conditional |= lower.trim_end() == "if-none-match: *";
        if !lower.starts_with("connection:") {
            headers.push_str(&line);
        }
    }
    headers.push_str("Connection: close\r\n\r\n");
    if target && !lose_response {
        seen.store(conditional, Ordering::SeqCst);
        client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }
    let mut backend = TcpStream::connect("127.0.0.1:31660").await?;
    backend.write_all(headers.as_bytes()).await?;
    if !target || seen.load(Ordering::SeqCst) {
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
        seen.store(true, Ordering::SeqCst);
    }
    Ok(())
}
