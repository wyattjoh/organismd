//! Asking the copier Worker for the objects, and writing them to the file.

use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use futures::stream::{self, StreamExt as _};
use reqwest::{Method, Response, StatusCode};
use ring::signature::Ed25519KeyPair;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::client::connection::client_builder;
use crate::client::objects::{Output, Shown};
use crate::objects::ids::Ids;
use crate::objects::{self, Header, Kind, Lines, ObjectEnd, Piece, Tally};
use crate::token::{hex, sha256_hex};

/// How long the copier has to answer, or to go on answering.
const IDLE: Duration = Duration::from_secs(60);

/// How long the first byte about one object may take: SQLite checks the whole object first.
const PATIENCE: Duration = Duration::from_secs(330);

/// How long the URL is given to stop answering as the copier.
const LEAVE: Duration = Duration::from_secs(30);

/// The most bytes that are read of why the copier didn't do something.
const MAX_SAID: usize = 4 << 10;

/// How long the copier, or one object, may take to be reached.
const REACH: Duration = Duration::from_secs(60);

/// How many objects are inspected at once.
const LOOKS: usize = 16;

/// The most names of one `ids` request, and the most bytes of them.
const BATCH: (usize, usize) = (1000, 900 * 1024);

/// The copier Worker at one origin, and what proves who each side is. It has no `Debug`, as it
/// holds the private key.
pub struct Copier {
    origin: String,
    run: String,
    key: Ed25519KeyPair,
    client: reqwest::Client,
    /// [`PATIENCE`], but in a test.
    patience: Duration,
}

impl Copier {
    pub fn new(origin: String, run: String, key: Ed25519KeyPair) -> anyhow::Result<Self> {
        let client = client_builder()
            .connect_timeout(IDLE)
            .build()
            .context("set up the HTTP client")?;
        Ok(Self {
            origin,
            run,
            key,
            client,
            patience: PATIENCE,
        })
    }

    fn path(&self, endpoint: &str) -> String {
        format!("/__organism/{}/{endpoint}", self.run)
    }

    /// Whether the answer is from this run's copier, and not the Worker's own code or another copier.
    fn ours(&self, response: &Response) -> bool {
        let run = response.headers().get("organism-copier");
        run.is_some_and(|run| *run == *self.run)
    }

    /// Whether the URL answers with this run, which an unsigned request is enough to see. No
    /// answer at all tells nothing.
    async fn answers(&self) -> Option<bool> {
        let url = format!("{}{}", self.origin, self.path(""));
        let request = self.client.get(url).timeout(Duration::from_secs(10));
        let response = request.send().await.ok()?;
        Some(self.ours(&response))
    }

    /// Waits until the URL answers with this run.
    pub async fn reached(&self) -> anyhow::Result<()> {
        let until = Instant::now() + REACH;
        while self.answers().await != Some(true) {
            if Instant::now() >= until {
                bail!(
                    "{} didn't answer as the copier within {} seconds",
                    self.origin,
                    REACH.as_secs()
                );
            }
            sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }

    /// Waits for the URL to stop answering with this run, and answers whether it still does, as
    /// far as any answer has said.
    pub async fn still_answers(&self) -> Option<bool> {
        let until = Instant::now() + LEAVE;
        let mut last = None;
        loop {
            let answer = self.answers().await;
            last = answer.or(last);
            if answer == Some(false) || Instant::now() >= until {
                return last;
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// The answer to one signed request, which is asked again while the copier or the object
    /// isn't there yet. It touches nothing, so asking twice does no harm.
    async fn post(&self, endpoint: &str, body: &Value) -> anyhow::Result<Response> {
        let path = self.path(endpoint);
        let body = body.to_string();
        let signed = format!("{path}\n{}", sha256_hex(body.as_bytes()));
        let signature = hex(self.key.sign(signed.as_bytes()).as_ref());
        // Asked again, a look at a large object would start over, and take as long.
        let patient = matches!(endpoint, "inspect" | "export");
        let head = if patient { self.patience } else { IDLE };
        let until = Instant::now() + REACH;
        let mut refused = None;
        loop {
            let request = self
                .client
                .request(Method::POST, format!("{}{path}", self.origin))
                .header("organism-signature", &signature)
                .body(body.clone());
            let why = match timeout(head, request.send()).await {
                Ok(Ok(response)) if self.ours(&response) => match response.status() {
                    StatusCode::SERVICE_UNAVAILABLE => {
                        let said = said(response).await;
                        refused = said.clone().or(refused);
                        said.unwrap_or_else(|| "it isn't reachable yet".to_owned())
                    }
                    status if status.is_success() => return Ok(response),
                    status => {
                        let said = said(response).await.unwrap_or_default();
                        bail!("the copier answered {endpoint} with {status}: {said}");
                    }
                },
                Ok(Ok(_)) => "the answer wasn't the copier's".to_owned(),
                Ok(Err(error)) => format!("{:#}", anyhow!(error.without_url())),
                Err(_) if patient => {
                    let why = format!(
                        "{endpoint} at {}: no answer came within {} seconds",
                        self.origin,
                        head.as_secs()
                    );
                    bail!(after(why, refused.as_deref()));
                }
                Err(_) => "no answer came".to_owned(),
            };
            if Instant::now() >= until {
                let why = format!("{endpoint} at {}: {why}", self.origin);
                let why = after(why, refused.as_deref());
                bail!("{why}, for {} seconds", REACH.as_secs());
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// The Cloudflare ID of each name, in order.
    pub async fn ids(&self, names: &[String]) -> anyhow::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Answer {
            ids: Vec<String>,
        }
        let mut ids = Vec::with_capacity(names.len());
        let mut left = names;
        while !left.is_empty() {
            let mut bytes = 0;
            let fits = (left.iter().take(BATCH.0))
                .take_while(|name| {
                    bytes += json!(name).to_string().len() + 1;
                    bytes <= BATCH.1
                })
                .count();
            let (batch, rest) = left.split_at(fits.max(1));
            let response = self.post("ids", &json!({ "names": batch })).await?;
            let answer: Answer = read(response).await?;
            if answer.ids.len() != batch.len() {
                bail!(
                    "the copier answered {} IDs for {} names",
                    answer.ids.len(),
                    batch.len()
                );
            }
            ids.extend(answer.ids);
            left = rest;
        }
        Ok(ids)
    }

    /// Whether the object holds nothing.
    async fn is_empty(&self, id: &str) -> anyhow::Result<bool> {
        #[derive(Deserialize)]
        struct Answer {
            empty: bool,
        }
        let response = self.post("inspect", &json!({ "id": id })).await?;
        Ok(read::<Answer>(response).await?.empty)
    }

    /// Writes the object `id` to the file, under the ID `file_id`.
    async fn export(
        &self,
        id: &str,
        file_id: &str,
        output: &mut Output,
        tally: &mut Tally,
    ) -> anyhow::Result<()> {
        let body = json!({ "id": id, "as": file_id });
        let mut response = self.post("export", &body).await?;
        if response.status() == StatusCode::NO_CONTENT {
            bail!("an object that held data holds nothing now");
        }
        let mut lines = Lines::default();
        let mut whole = false;
        loop {
            let chunk = timeout(IDLE, response.chunk())
                .await
                .map_err(|_| anyhow!("the copier sent nothing for {} seconds", IDLE.as_secs()))?
                .map_err(|error| {
                    anyhow!(error.without_url()).context("the answer ended before the object did")
                })?;
            let Some(chunk) = chunk else {
                break;
            };
            let mut chunk = &chunk[..];
            while let Some(piece) = lines.next(&mut chunk)? {
                let bytes = match piece {
                    Piece::Record(Kind::Control, line) => {
                        #[derive(Deserialize)]
                        struct Control {
                            message: Option<String>,
                        }
                        if let Some(message) = objects::parse::<Control>(line)?.message {
                            bail!("the copier reported: {message}");
                        }
                        continue;
                    }
                    _ if whole => bail!("the object goes on after its end"),
                    Piece::Bytes(bytes) => bytes,
                    Piece::Record(Kind::ObjectEnd, line) => {
                        let end: ObjectEnd = objects::parse(line)?;
                        if end.id != file_id {
                            bail!("the copier answered with another object");
                        }
                        tally.object(&end);
                        whole = true;
                        line
                    }
                    Piece::Record(..) => bail!("the copier answered with the end of a file"),
                };
                tally.bytes(bytes);
                output.write(bytes)?;
            }
        }
        if !whole || !lines.between_lines() {
            bail!("the answer ended before the object did");
        }
        Ok(())
    }
}

/// `why`, with what the copier `said` before, which tells more than a later silence.
fn after(why: String, said: Option<&str>) -> String {
    match said.filter(|said| !why.ends_with(said)) {
        Some(said) => format!("{why}, after: {said}"),
        None => why,
    }
}

/// The copier's `error`, if that is what it answered.
async fn said(mut response: Response) -> Option<String> {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    let body = async {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_SAID {
                return None;
            }
        }
        Some(body)
    };
    let body = timeout(IDLE, body).await.ok()??;
    Some(serde_json::from_slice::<Refusal>(&body).ok()?.error)
}

async fn read<T: DeserializeOwned>(response: Response) -> anyhow::Result<T> {
    let body = timeout(IDLE, response.bytes())
        .await
        .map_err(|_| anyhow!("the copier sent nothing for {} seconds", IDLE.as_secs()))?
        .map_err(|error| anyhow!(error.without_url()))?;
    serde_json::from_slice(&body).context("the copier's answer can't be read")
}

/// What was written.
pub struct Exported {
    pub objects: u64,
    /// The names whose objects hold nothing.
    pub empty: Vec<String>,
}

/// Writes to `output` a whole file of those of `names`, whose Cloudflare IDs are `ids`, that
/// hold data, of the `stored` that the namespace has. `header` says how many there are, so each
/// is looked at first.
pub async fn write(
    copier: &Copier,
    names: &[String],
    ids: &[String],
    mut header: Header,
    output: &mut Output,
    stored: usize,
) -> anyhow::Result<Exported> {
    let mut shown = Shown::default();
    let (mut held, mut empty) = (Vec::new(), Vec::new());
    let looks = names.iter().zip(ids).map(|(name, id)| async move {
        let empty = copier.is_empty(id).await;
        empty.map(|empty| (name, id, empty))
    });
    // The Worker is down meanwhile, and each look is mostly a wait.
    let mut looks = stream::iter(looks).buffered(LOOKS).enumerate();
    while let Some((looked, look)) = looks.next().await {
        if shown.is_due("inspecting") {
            super::say!("inspecting: {looked} of {} objects", names.len());
        }
        let (name, id, is_empty) = look?;
        if is_empty {
            empty.push(name.clone());
        } else {
            held.push((name, id));
        }
    }
    if held.is_empty() {
        // Cloudflare's list lags by minutes.
        let listed = match stored {
            0 => "Cloudflare's list shows no object with data, but it can lag by several minutes"
                .to_owned(),
            _ => format!(
                "the namespace had at least {stored} objects with data before the Worker went down"
            ),
        };
        bail!(
            "none of the names holds data, though {listed}; objects in a jurisdiction can't be \
             found by name"
        );
    }
    header.objects = held.len() as u64;
    let file_ids = Ids::new(&header.unique_key);
    let mut tally = Tally::default();
    let line = objects::line(&header)?;
    tally.bytes(&line);
    output.write(&line)?;
    for (done, (name, id)) in held.iter().enumerate() {
        if shown.is_due("exporting") {
            super::say!("exporting: {done} of {} objects", held.len());
        }
        let file_id = file_ids.of_name(name).to_string();
        copier
            .export(id, &file_id, output, &mut tally)
            .await
            .with_context(|| format!("object {name:?}"))?;
    }
    output.write(&objects::line(&tally.end())?)?;
    Ok(Exported {
        objects: header.objects,
        empty,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn key() -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap()
    }

    #[tokio::test]
    async fn what_the_copier_said_is_kept_when_no_answer_comes_in_time() {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for (number, stream) in listener.incoming().enumerate() {
                let mut stream = std::io::BufReader::new(stream.unwrap());
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    stream.read_line(&mut line).unwrap();
                }
                if number == 0 {
                    // The request's body too, so that closing sends no reset.
                    stream.consume(stream.buffer().len());
                    let said = r#"{"error":"boom"}"#;
                    let head = "HTTP/1.1 503 x\r\norganism-copier: run\r\nconnection: close";
                    let length = said.len();
                    let answer = format!("{head}\r\ncontent-length: {length}\r\n\r\n{said}");
                    stream.get_mut().write_all(answer.as_bytes()).unwrap();
                }
                held.push(stream);
            }
        });
        let mut copier = Copier::new(origin, "run".into(), key()).unwrap();
        copier.patience = Duration::from_millis(200);
        let error = copier.is_empty("id").await.unwrap_err().to_string();
        assert!(error.contains("within 0 seconds, after: boom"), "{error}");
    }

    #[tokio::test]
    async fn a_look_that_gets_no_answer_in_time_is_not_asked_again() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream.unwrap();
                // Held open, unanswered, until the client gives up.
                std::thread::spawn(move || std::io::copy(&mut stream.by_ref(), &mut Vec::new()));
            }
        });
        let mut copier = Copier::new(origin, "run".into(), key()).unwrap();
        copier.patience = Duration::from_millis(200);
        let error = copier.is_empty("id").await.unwrap_err().to_string();
        assert!(error.contains("no answer came within"), "{error}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
