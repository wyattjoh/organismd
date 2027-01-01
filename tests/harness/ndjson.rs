//! A streamed NDJSON response from the TCP API, such as `GET /events` or
//! `GET /apps/{name}/logs`, read chunk by chunk as it arrives.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

/// The connection an NDJSON stream is read from, its read timeout set.
trait Connection: Read + Write {}
impl<T: Read + Write> Connection for T {}

/// An open NDJSON stream past its headers.
pub struct Ndjson {
    reader: BufReader<Box<dyn Connection + Send>>,
    pending: Vec<u8>,
}

impl Ndjson {
    /// Sends `GET path` with `token` as the bearer to the TCP API at
    /// `address` and reads past a 200's headers, failing the test on any
    /// other status. A read waits at most `read_timeout`.
    pub fn open(address: SocketAddr, path: &str, token: &str, read_timeout: Duration) -> Self {
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let headers = format!("Host: {address}\r\nAuthorization: Bearer {token}\r\n");
        Self::request(Box::new(socket), "GET", path, &headers)
    }

    /// As [`Self::open_local`], for a `POST` with no body.
    pub fn post_local(socket: &Path, path: &str, read_timeout: Duration) -> Self {
        let socket = UnixStream::connect(socket).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        let headers = "Host: organismd\r\nContent-Length: 0\r\n";
        Self::request(Box::new(socket), "POST", path, headers)
    }

    /// As [`Self::post_local`], with `body`.
    pub fn send_local(socket: &Path, path: &str, body: &[u8], read_timeout: Duration) -> Self {
        let mut socket = UnixStream::connect(socket).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        let length = body.len();
        write!(
            socket,
            "POST {path} HTTP/1.1\r\nHost: organismd\r\nContent-Length: {length}\r\n\r\n"
        )
        .unwrap();
        socket.write_all(body).unwrap();
        Self::answer(Box::new(socket), "POST", path)
    }

    /// As [`Self::open`], for a `POST` with no body.
    pub fn post(address: SocketAddr, path: &str, token: &str, read_timeout: Duration) -> Self {
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        let headers =
            format!("Host: {address}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n");
        Self::request(Box::new(socket), "POST", path, &headers)
    }

    /// As [`Self::open`], over the Unix socket at `socket`, with no token.
    pub fn open_local(socket: &Path, path: &str, read_timeout: Duration) -> Self {
        let socket = UnixStream::connect(socket).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        Self::request(Box::new(socket), "GET", path, "Host: organismd\r\n")
    }

    fn request(
        mut socket: Box<dyn Connection + Send>,
        method: &str,
        path: &str,
        headers: &str,
    ) -> Self {
        write!(socket, "{method} {path} HTTP/1.1\r\n{headers}\r\n").unwrap();
        Self::answer(socket, method, path)
    }

    fn answer(socket: Box<dyn Connection + Send>, method: &str, path: &str) -> Self {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("200"), "{method} {path}: {line}");
        loop {
            line.clear();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "{method} {path} ended before its headers"
            );
            if line == "\r\n" {
                break;
            }
        }
        Self {
            reader,
            pending: Vec::new(),
        }
    }

    /// The body's next chunk, or `None` once the body ends.
    fn chunk(&mut self) -> Option<Vec<u8>> {
        let mut size = String::new();
        self.reader.read_line(&mut size).unwrap();
        let size = usize::from_str_radix(size.trim().split(';').next().unwrap(), 16).unwrap();
        let mut chunk = vec![0; size + 2];
        self.reader.read_exact(&mut chunk).unwrap();
        chunk.truncate(size);
        (size > 0).then_some(chunk)
    }

    /// The next value, or `None` once the stream ends.
    pub fn next_value(&mut self) -> Option<Value> {
        let line = self.next_line()?;
        Some(serde_json::from_slice(&line).unwrap())
    }

    /// The next line as it was sent, its newline included, or `None` once the
    /// stream ends.
    pub fn next_line(&mut self) -> Option<Vec<u8>> {
        let mut searched = 0;
        loop {
            let end = (self.pending[searched..].iter()).position(|byte| *byte == b'\n');
            if let Some(end) = end {
                return Some(self.pending.drain(..=searched + end).collect());
            }
            searched = self.pending.len();
            let chunk = self.chunk()?;
            self.pending.extend(chunk);
        }
    }

    /// Every value up to and including the first that `accept` takes,
    /// failing the test should the stream end or `within` pass first.
    pub fn until(&mut self, within: Duration, accept: impl Fn(&Value) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + within;
        let mut values = Vec::new();
        loop {
            assert!(Instant::now() < deadline, "no value arrived in {within:?}");
            let value = self.next_value().expect("the stream ended");
            let accepted = accept(&value);
            values.push(value);
            if accepted {
                return values;
            }
        }
    }

    /// Whether an idle stream is still open once its read timeout passes:
    /// one that ended has its last chunk, or the end of the connection, to
    /// read instead.
    pub fn idles(&mut self) -> bool {
        self.pending.is_empty()
            && (self.reader.fill_buf()).is_err_and(|error| {
                matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
            })
    }

    /// Reads values until the stream ends.
    pub fn finish(&mut self) {
        while self.next_value().is_some() {}
    }

    /// Reads values until the stream ends, failing the test should
    /// `within` pass first, even while values still arrive.
    pub fn finish_within(&mut self, within: Duration) {
        let deadline = Instant::now() + within;
        while self.next_value().is_some() {
            assert!(
                Instant::now() < deadline,
                "still streaming after {within:?}"
            );
        }
    }

    /// What is left of the response, raw, once the server closes the
    /// connection.
    pub fn rest(mut self) -> Vec<u8> {
        let mut rest = std::mem::take(&mut self.pending);
        self.reader.read_to_end(&mut rest).unwrap();
        rest
    }
}
