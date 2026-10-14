//! A streamed NDJSON response from the TCP API, such as `GET /events` or
//! `GET /apps/{name}/logs`, read chunk by chunk as it arrives.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde_json::Value;

/// An open NDJSON stream past its headers.
pub struct Ndjson {
    reader: BufReader<TcpStream>,
    pending: Vec<u8>,
}

impl Ndjson {
    /// Sends `GET path` with `token` as the bearer to the TCP API at
    /// `address` and reads past a 200's headers, failing the test on any
    /// other status. A read waits at most `read_timeout`.
    pub fn open(address: SocketAddr, path: &str, token: &str, read_timeout: Duration) -> Self {
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
        socket.set_read_timeout(Some(read_timeout)).unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(
            socket,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
        .unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("200"), "GET {path}: {line}");
        loop {
            line.clear();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "GET {path} ended before its headers"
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
        loop {
            if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let value = serde_json::from_slice(&self.pending[..end]).unwrap();
                self.pending.drain(..=end);
                return Some(value);
            }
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

    /// Reads values until the stream ends.
    pub fn finish(&mut self) {
        while self.next_value().is_some() {}
    }

    /// What is left of the response, raw, once the server closes the
    /// connection.
    pub fn rest(mut self) -> Vec<u8> {
        let mut rest = std::mem::take(&mut self.pending);
        self.reader.read_to_end(&mut rest).unwrap();
        rest
    }
}
