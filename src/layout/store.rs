//! One App's Prefix as a conversion reaches it: every request is counted,
//! none starts once the conversion has to stop, and every write runs under
//! the Bucket lease's fence.

use std::sync::Mutex;

use anyhow::Context as _;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, UpdateVersion};
use tokio_util::sync::CancellationToken;

use super::{Error, Result, refused};
use crate::lease;

/// How many keys S3 answers per LIST, and takes per DeleteObjects.
const PAGE: usize = 1000;

/// The largest record or lease [`Store::get`] reads: the App's own Instance
/// can write its Prefix, and workerd writes under 200 bytes.
pub(super) const MAX_RECORD: u64 = 4 << 10;

/// The largest alarm entry that is read: it holds an object's name.
pub(super) const MAX_NAME: u64 = 64 << 10;

/// The requests made, by kind. A listing counts one LIST for each page S3
/// answers, and a delete one for each key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    pub list: usize,
    pub get: usize,
    pub put: usize,
    pub delete: usize,
}

pub(super) struct Store<'a> {
    store: &'a dyn ObjectStore,
    fence: &'a CancellationToken,
    stop: &'a CancellationToken,
    app: String,
    /// The layout converted to, for what an operator reads.
    to: u32,
    /// `<app>/v1/`; every key below is relative to it.
    root: String,
    requests: Mutex<Requests>,
}

impl<'a> Store<'a> {
    pub fn new(
        store: &'a dyn ObjectStore,
        app: &str,
        fence: &'a CancellationToken,
        stop: &'a CancellationToken,
    ) -> Self {
        Self {
            store,
            fence,
            stop,
            app: app.to_string(),
            to: 2,
            root: format!("{app}/v1/"),
            requests: Mutex::default(),
        }
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    /// The same, for a conversion to layout `to`.
    pub fn to(self, to: u32) -> Self {
        Self { to, ..self }
    }

    pub fn converts_to(&self) -> u32 {
        self.to
    }

    pub fn requests(&self) -> Requests {
        *self.requests.lock().unwrap()
    }

    /// Counts requests made before, by another `Store` of the same run.
    pub fn count(&self, before: Requests) {
        self.begin(|requests| {
            requests.list += before.list;
            requests.get += before.get;
            requests.put += before.put;
            requests.delete += before.delete;
        });
    }

    fn begin(&self, count: impl FnOnce(&mut Requests)) {
        count(&mut self.requests.lock().unwrap());
    }

    /// Refuses to go on once the conversion has to stop.
    fn go_on(&self) -> Result<()> {
        match self.stop.is_cancelled() {
            true => Err(stopped()),
            false => Ok(()),
        }
    }

    /// Waits for `duration`, or fails once the conversion has to stop.
    pub async fn sleep(&self, duration: std::time::Duration) -> Result<()> {
        tokio::select! {
            () = self.stop.cancelled() => Err(stopped()),
            () = tokio::time::sleep(duration) => Ok(()),
        }
    }

    /// The path of `key` exactly as it was listed. `Path::from` would encode
    /// some characters, and so name another object.
    fn path(&self, key: &str) -> anyhow::Result<Path> {
        Path::parse(format!("{}{key}", self.root)).with_context(|| format!("name {key}"))
    }

    /// Hands `each` every key under `under/`, and its object's size.
    pub async fn list(&self, under: &str, mut each: impl FnMut(&str, u64)) -> Result<()> {
        self.go_on()?;
        let mut listed = self.store.list(Some(&self.path(under)?));
        let mut keys: usize = 0;
        while let Some(object) = listed.next().await {
            let object = object.with_context(|| format!("list {under}/"))?;
            let key = object.location.as_ref().strip_prefix(&self.root);
            let key = key.with_context(|| format!("{} is outside the App", object.location))?;
            each(key, object.size);
            keys += 1;
            self.go_on()?;
        }
        self.begin(|requests| requests.list += keys.div_ceil(PAGE).max(1));
        Ok(())
    }

    /// The object at `key` and its version, or `None` when there is none.
    /// Refuses one over [`MAX_RECORD`].
    pub async fn get(&self, key: &str) -> Result<Option<(Bytes, UpdateVersion)>> {
        self.get_up_to(key, MAX_RECORD).await
    }

    /// [`Store::get`], refusing an object over `limit` bytes before its body
    /// is read.
    pub async fn get_up_to(&self, key: &str, limit: u64) -> Result<Option<(Bytes, UpdateVersion)>> {
        self.get_listed(key, u64::MAX, limit).await
    }

    /// [`Store::get_up_to`] an object listed with `listed` bytes. One that has
    /// grown since is for a later run, which counts it as it is then.
    pub async fn get_listed(
        &self,
        key: &str,
        listed: u64,
        limit: u64,
    ) -> Result<Option<(Bytes, UpdateVersion)>> {
        self.go_on()?;
        self.begin(|requests| requests.get += 1);
        let result = match self.store.get(&self.path(key)?).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(anyhow::Error::from(error).context(format!("read {key}")))?,
        };
        let size = result.meta.size;
        if size > limit {
            return refused(self, format!("{key} is {size} bytes, over {limit}"));
        }
        if size > listed {
            Err(anyhow::anyhow!("{key} grew after it was listed"))?;
        }
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        let body = result.bytes().await;
        Ok(Some((
            body.with_context(|| format!("read {key}"))?,
            version,
        )))
    }

    pub async fn put(&self, key: &str, body: Bytes) -> Result<()> {
        match self.put_if(key, body, PutMode::Overwrite).await? {
            true => Ok(()),
            false => Err(anyhow::anyhow!("write {key}: refused"))?,
        }
    }

    /// Writes `key` as `mode` allows, and answers whether it did. The store
    /// client sends a write again whose answer it lost, so `false` can also
    /// mean that this very write landed.
    pub async fn put_if(&self, key: &str, body: Bytes, mode: PutMode) -> Result<bool> {
        self.go_on()?;
        self.begin(|requests| requests.put += 1);
        let written = lease::guard(self.fence, async {
            let options = PutOptions::from(mode);
            let path = self.path(key)?;
            match self.store.put_opts(&path, body.into(), options).await {
                Ok(_) => Ok(true),
                Err(
                    object_store::Error::AlreadyExists { .. }
                    | object_store::Error::Precondition { .. },
                ) => Ok(false),
                Err(error) => Err(error.into()),
            }
        });
        Ok(written.await.with_context(|| format!("write {key}"))?)
    }

    /// Deletes `keys`; one already gone is fine.
    pub async fn delete(&self, keys: &[String]) -> Result<()> {
        for batch in keys.chunks(PAGE) {
            self.go_on()?;
            self.begin(|requests| requests.delete += batch.len());
            let paths = batch.iter().map(|key| self.path(key));
            let paths: Vec<_> = paths.collect::<anyhow::Result<_>>()?;
            let deleted = lease::guard(self.fence, async {
                let deleted = self
                    .store
                    .delete_stream(futures::stream::iter(paths.into_iter().map(Ok)).boxed());
                deleted
                    .filter(|deleted| {
                        let gone = matches!(deleted, Err(object_store::Error::NotFound { .. }));
                        futures::future::ready(!gone)
                    })
                    .try_for_each(|_| futures::future::ok(()))
                    .await?;
                Ok(())
            });
            deleted
                .await
                .with_context(|| format!("delete {} and others", batch[0]))?;
        }
        Ok(())
    }
}

fn stopped() -> Error {
    Error::Retry(anyhow::anyhow!("the conversion was stopped"))
}
