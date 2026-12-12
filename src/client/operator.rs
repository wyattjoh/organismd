//! KV and R2 commands over the local management socket.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, bail};
use axum::body::Body;
use clap::{Args, Subcommand};
use http_body_util::BodyExt as _;
use hyper::{Method, Request, header};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::AsyncWriteExt as _;

#[derive(Subcommand)]
pub enum Kv {
    /// Stream the key's bytes to stdout.
    Get(Key),
    /// Set a key's value from a file, stdin, or an inline value.
    Put {
        #[command(flatten)]
        key: Key,
        #[command(flatten)]
        input: Input,
        /// JSON metadata.
        #[arg(long)]
        metadata: Option<String>,
        /// Expiration timestamp in seconds since the Unix epoch.
        #[arg(long, conflicts_with = "expiration_ttl")]
        expiration: Option<u64>,
        /// Seconds until expiration (at least 60).
        #[arg(long)]
        expiration_ttl: Option<u64>,
    },
    /// Delete a key.
    Delete(Key),
    /// List a page of keys as JSON.
    List(List),
    /// Read or mutate multiple keys using a JSON request.
    Bulk {
        #[command(subcommand)]
        command: Bulk,
    },
}

#[derive(Subcommand)]
pub enum R2 {
    /// Stream the object's bytes to stdout.
    Get {
        #[command(flatten)]
        key: Key,
        /// Restrict the download to one HTTP byte range (e.g. bytes=0-99).
        #[arg(long)]
        range: Option<String>,
    },
    /// Print the object's HTTP metadata headers.
    Head(Key),
    /// Upload an object from a file, stdin, or an inline value.
    Put {
        #[command(flatten)]
        key: Key,
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        content_type: Option<String>,
    },
    /// Delete an object.
    Delete(Key),
    /// List a page of objects as JSON.
    List {
        #[command(flatten)]
        page: List,
        #[arg(long)]
        delimiter: Option<String>,
        #[arg(long)]
        start_after: Option<String>,
    },
    /// Delete up to 1000 objects from a JSON keys array envelope.
    MultiDelete(Batch),
}

#[derive(Subcommand)]
pub enum Bulk {
    /// Get values given a JSON object with a keys array.
    Get(Batch),
    /// Put values given a JSON object with an entries array.
    Put(Batch),
    /// Delete keys given a JSON object with a keys array.
    Delete(Batch),
}

#[derive(Args)]
pub struct Key {
    /// Deployed KV namespace ID or R2 bucket name.
    resource: String,
    key: String,
}

#[derive(Args)]
pub struct List {
    /// Deployed KV namespace ID or R2 bucket name.
    resource: String,
    #[arg(long)]
    prefix: Option<String>,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long)]
    limit: Option<u32>,
}

#[derive(Args)]
pub struct Input {
    /// Inline UTF-8 value; when omitted, read from --file or stdin.
    value: Option<String>,
    /// Read the value from a local file, or use '-' for stdin.
    #[arg(long, conflicts_with = "value")]
    file: Option<PathBuf>,
}

#[derive(Args)]
pub struct Batch {
    /// Deployed KV namespace ID or R2 bucket name.
    resource: String,
    /// Read JSON from a local file, or use '-' for stdin.
    #[arg(long, default_value = "-")]
    file: PathBuf,
}

#[derive(Default)]
enum Output {
    #[default]
    Raw,
    Json,
    PerKey,
    Headers,
}

struct Call {
    path: String,
    method: Method,
    headers: Vec<(header::HeaderName, String)>,
    query: Vec<(&'static str, String)>,
    input: Option<Input>,
    output: Output,
}

impl Call {
    fn new(storage: &str, method: Method, resource: &str, suffix: &str) -> Self {
        Self {
            path: format!("/{storage}/{}/{suffix}", encoded(resource)),
            method,
            headers: Vec::new(),
            query: Vec::new(),
            input: None,
            output: Output::Raw,
        }
    }

    fn key(storage: &str, method: Method, key: Key) -> Self {
        let collection = if storage == "kv" { "keys" } else { "objects" };
        Self::new(
            storage,
            method,
            &key.resource,
            &format!("{collection}/{}", encoded(&key.key)),
        )
    }

    fn list(storage: &str, list: List) -> Self {
        let mut call = Self::new(storage, Method::GET, &list.resource, "list");
        call.option("prefix", list.prefix);
        call.option("cursor", list.cursor);
        call.option("limit", list.limit);
        call.output = Output::Json;
        call
    }

    fn batch(storage: &str, suffix: &str, batch: Batch, output: Output) -> Self {
        let mut call = Self::new(storage, Method::POST, &batch.resource, suffix);
        call.input = Some(Input {
            value: None,
            file: Some(batch.file),
        });
        call.headers
            .push((header::CONTENT_TYPE, "application/json".into()));
        call.output = output;
        call
    }

    fn option(&mut self, key: &'static str, value: Option<impl ToString>) {
        if let Some(value) = value {
            self.query.push((key, value.to_string()));
        }
    }

    async fn send(self, socket: &Path, app: &str) -> anyhow::Result<()> {
        let mut path = format!("{}{}", super::apps::app_path(app), self.path);
        for (index, (name, value)) in self.query.into_iter().enumerate() {
            path.push(if index == 0 { '?' } else { '&' });
            path.push_str(name);
            path.push('=');
            path.extend(encoded(&value));
        }
        let mut request = Request::builder()
            .method(self.method)
            .uri(path)
            .header(header::HOST, "organismd");
        for (name, value) in self.headers {
            request = request.header(name, value);
        }
        let body = if let Some(input) = self.input {
            let (length, body) = input.body().await?;
            if let Some(length) = length {
                request = request.header(header::CONTENT_LENGTH, length);
            }
            body
        } else {
            Body::empty()
        };
        let response =
            crate::http::send_request(super::connect(socket).await?, request.body(body)?).await?;
        let (parts, mut incoming) = response.into_parts();
        if !parts.status.is_success() {
            let message = http_body_util::Limited::new(incoming, 64 * 1024)
                .collect()
                .await;
            let message = message.map(|body| body.to_bytes()).unwrap_or_default();
            return Err(super::answered(parts.status, &message));
        }
        if matches!(self.output, Output::Headers) {
            for (name, value) in &parts.headers {
                if name != header::DATE {
                    println!("{name}: {}", value.to_str()?);
                }
            }
            return Ok(());
        }
        if matches!(self.output, Output::PerKey) {
            let body = incoming.collect().await?.to_bytes();
            let results: Results =
                serde_json::from_slice(&body).context("decode KV bulk results")?;
            super::apps::print_json(&body, true)?;
            if results
                .results
                .iter()
                .any(|item| !(200..300).contains(&item.status))
            {
                bail!("one or more KV operations failed");
            }
            return Ok(());
        }
        let mut stdout = tokio::io::stdout();
        let mut wrote = false;
        while let Some(frame) = incoming.frame().await {
            if let Ok(bytes) = frame?.into_data() {
                stdout.write_all(&bytes).await?;
                wrote |= !bytes.is_empty();
            }
        }
        if wrote && matches!(self.output, Output::Json) {
            stdout.write_all(b"\n").await?;
        }
        stdout.flush().await?;
        Ok(())
    }
}

#[derive(serde::Deserialize)]
struct Results {
    results: Vec<KeyResult>,
}

#[derive(serde::Deserialize)]
struct KeyResult {
    status: u16,
}

impl Input {
    async fn body(self) -> anyhow::Result<(Option<u64>, Body)> {
        if let Some(value) = self.value {
            return Ok((Some(value.len() as u64), Body::from(value)));
        }
        if let Some(path) = self.file.filter(|path| path != Path::new("-")) {
            let file = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("open {}", path.display()))?;
            let metadata = file.metadata().await?;
            let length = metadata.is_file().then_some(metadata.len());
            return Ok((length, crate::http::reader_body(file)));
        }
        // A blocking terminal or pipe read must not hold the Tokio runtime
        // open after the server refuses the request or the deadline expires.
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            while !sender.is_closed() {
                let mut buffer = vec![0; 64 * 1024];
                match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        buffer.truncate(count);
                        if sender
                            .blocking_send(Ok(bytes::Bytes::from(buffer)))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                }
            }
        });
        Ok((
            None,
            Body::from_stream(futures::stream::unfold(receiver, |mut rx| async {
                rx.recv().await.map(|item| (item, rx))
            })),
        ))
    }
}

fn encoded(value: &str) -> percent_encoding::PercentEncode<'_> {
    utf8_percent_encode(value, NON_ALPHANUMERIC)
}

pub async fn kv(socket: &Path, timeout: Duration, app: &str, command: Kv) -> anyhow::Result<()> {
    let call = match command {
        Kv::Get(key) => Call::key("kv", Method::GET, key),
        Kv::Delete(key) => Call::key("kv", Method::DELETE, key),
        Kv::List(list) => Call::list("kv", list),
        Kv::Put {
            key,
            input,
            metadata,
            expiration,
            expiration_ttl,
        } => {
            let mut call = Call::key("kv", Method::PUT, key);
            call.input = Some(input);
            if let Some(metadata) = metadata {
                let value: serde_json::Value =
                    serde_json::from_str(&metadata).context("invalid --metadata JSON")?;
                let ascii: String = serde_json::to_string(&value)?
                    .encode_utf16()
                    .map(|c| {
                        if c < 128 {
                            (c as u8 as char).to_string()
                        } else {
                            format!("\\u{c:04x}")
                        }
                    })
                    .collect();
                call.headers
                    .push((header::HeaderName::from_static("cf-kv-metadata"), ascii));
            }
            call.option("expiration", expiration);
            call.option("expiration_ttl", expiration_ttl);
            call
        }
        Kv::Bulk { command } => match command {
            Bulk::Get(batch) => Call::batch("kv", "bulk/get", batch, Output::Json),
            Bulk::Put(batch) => Call::batch("kv", "bulk/put", batch, Output::PerKey),
            Bulk::Delete(batch) => Call::batch("kv", "bulk/delete", batch, Output::PerKey),
        },
    };
    timed(call, socket, timeout, app).await
}

pub async fn r2(socket: &Path, timeout: Duration, app: &str, command: R2) -> anyhow::Result<()> {
    let call = match command {
        R2::Get { key, range } => {
            let mut call = Call::key("r2", Method::GET, key);
            if let Some(range) = range {
                call.headers.push((header::RANGE, range));
            }
            call
        }
        R2::Head(key) => {
            let mut call = Call::key("r2", Method::HEAD, key);
            call.output = Output::Headers;
            call
        }
        R2::Put {
            key,
            input,
            content_type,
        } => {
            let mut call = Call::key("r2", Method::PUT, key);
            call.input = Some(input);
            if let Some(content_type) = content_type {
                call.headers.push((header::CONTENT_TYPE, content_type));
            }
            call.output = Output::Json;
            call
        }
        R2::Delete(key) => Call::key("r2", Method::DELETE, key),
        R2::List {
            page,
            delimiter,
            start_after,
        } => {
            let mut call = Call::list("r2", page);
            call.option("delimiter", delimiter);
            call.option("startAfter", start_after);
            call
        }
        R2::MultiDelete(batch) => Call::batch("r2", "multi-delete", batch, Output::Raw),
    };
    timed(call, socket, timeout, app).await
}

async fn timed(call: Call, socket: &Path, timeout: Duration, app: &str) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, call.send(socket, app))
        .await
        .context("Operator request timed out")?
}
