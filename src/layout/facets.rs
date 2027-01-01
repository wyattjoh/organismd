//! Whether a Durable Object has facets: child databases that the App makes
//! with `ctx.facets`. workerd keeps each as a lane of its own in the object's
//! log, and gives no other code than the object's own a way to list them.

use std::io::Read;

use anyhow::{Context as _, ensure};
use bytes::{Buf as _, Bytes};
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{GetResult, ObjectStore, ObjectStoreExt as _};
use tokio::sync::mpsc;

use super::log::{File, Lanes, plan};
use super::store::MAX_RECORD;
use super::{MAX_KEYS, Record};

/// How many files of one object are requested at once.
const FILES: usize = 4;

/// How often an object is read again that an Instance changed meanwhile.
const ATTEMPTS: usize = 5;

/// Whether the object whose files are below `object` has a facet.
///
/// An Instance may run, as long as it serves no code that makes or deletes
/// facets: a copier with a due alarm takes the object over, which copies the
/// state into a new session and deletes the one before. It names the new one
/// in `leader.json` first, so a read counts only if that still says the same.
/// No message quotes what the App wrote.
pub async fn has_facets(store: &dyn ObjectStore, object: &str) -> anyhow::Result<bool> {
    for _ in 0..ATTEMPTS {
        let session = session(store, object).await?;
        // workerd starts an object without a record empty, and recovers
        // nothing from session 0.
        let Some(session) = session.filter(|session| *session != 0) else {
            return Ok(false);
        };
        let found = read(store, object, session).await;
        if found.as_ref().is_err_and(gone) || self::session(store, object).await? != Some(session) {
            continue;
        }
        return found;
    }
    anyhow::bail!("its log changed each time it was read")
}

fn gone(error: &anyhow::Error) -> bool {
    let error = error.downcast_ref::<object_store::Error>();
    matches!(error, Some(object_store::Error::NotFound { .. }))
}

/// The session that the next Instance to open the object recovers.
async fn session(store: &dyn ObjectStore, object: &str) -> anyhow::Result<Option<u32>> {
    let result = match store
        .get(&Path::parse(format!("{object}/leader.json"))?)
        .await
    {
        Ok(result) => result,
        Err(object_store::Error::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(anyhow::Error::from(error).context("read leader.json")),
    };
    ensure!(result.meta.size <= MAX_RECORD, "leader.json is too large");
    let body = result.bytes().await.context("read leader.json")?;
    let record = serde_json::from_slice::<Record>(&body).ok();
    let session = record
        .filter(|record| record.from <= record.epoch)
        .and_then(|record| u32::try_from(record.from).ok());
    Ok(Some(session.context("leader.json is no leader record")?))
}

/// Whether a facet is left at the end of `session`.
async fn read(store: &dyn ObjectStore, object: &str, session: u32) -> anyhow::Result<bool> {
    let mut files = Vec::new();
    // Batches first, as workerd does: a snapshot that replaces them is there
    // before they go.
    for snapshot in [false, true] {
        let any = File {
            snapshot,
            session,
            frame: 0,
        };
        let key = any.key();
        let directory = key.rsplit_once('/').expect("three parts").0;
        let mut listed = store.list(Some(&Path::parse(format!("{object}/{directory}"))?));
        while let Some(found) = listed.try_next().await.context("list its log")? {
            let key = found.location.as_ref().strip_prefix(object);
            let file = key.and_then(|key| File::parse(key.strip_prefix('/')?));
            files.extend(file.filter(|file| file.session == session));
            ensure!(files.len() <= MAX_KEYS, "its log has too many files");
        }
    }
    let bodies = plan(&files).into_iter().map(|file| async move {
        let path = Path::parse(format!("{object}/{}", file.key()))?;
        anyhow::Ok((file, store.get(&path).await?))
    });
    let mut bodies = futures::stream::iter(bodies).buffered(FILES);
    let mut lanes = Lanes::new(session);
    while let Some((file, body)) = bodies.try_next().await? {
        lanes = apply(lanes, file, body).await?;
    }
    lanes.facets()
}

/// Applies `file` to `lanes` on a blocking thread, as its `body` comes in. Of
/// a snapshot, hardly more comes than is read.
async fn apply(mut lanes: Lanes, file: File, body: GetResult) -> anyhow::Result<Lanes> {
    let (chunks, received) = mpsc::channel(1);
    let chunk = Bytes::new();
    let applied = tokio::task::spawn_blocking(move || {
        (lanes.apply(file, Chunks { chunk, received })).map(|()| lanes)
    });
    let mut body = body.into_stream();
    // The sender goes before the thread is waited for, which ends its read.
    let sent = async move {
        while let Some(chunk) = body.try_next().await? {
            if chunks.send(chunk).await.is_err() {
                break;
            }
        }
        anyhow::Ok(())
    };
    sent.await.with_context(|| file.key())?;
    applied.await.context("the reader stopped")?
}

/// The chunks received, one after the other.
struct Chunks {
    chunk: Bytes,
    received: mpsc::Receiver<Bytes>,
}

impl Read for Chunks {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        while self.chunk.is_empty() {
            let Some(chunk) = self.received.blocking_recv() else {
                return Ok(0);
            };
            self.chunk = chunk;
        }
        let read = into.len().min(self.chunk.len());
        self.chunk.copy_to_slice(&mut into[..read]);
        Ok(read)
    }
}
