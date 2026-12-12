//! D1 management requests use the acknowledged Instance's private socket.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::sync::{OwnedMutexGuard, watch};

use super::workerd_instance::WorkerdInstance;
use super::{Error, Supervisor, live_in, not_found};
use crate::access::{Scope, reach_app};

pub(crate) enum D1Error {
    Failure(Error),
    Unavailable(String),
}

impl From<Error> for D1Error {
    fn from(error: Error) -> Self {
        Self::Failure(error)
    }
}

pub(crate) struct Session {
    supervisor: Arc<Supervisor>,
    node: Arc<WorkerdInstance>,
    cancelled: watch::Receiver<bool>,
    _roll: OwnedMutexGuard<()>,
}

impl Supervisor {
    pub(crate) fn d1_session(
        self: &Arc<Self>,
        name: &str,
        scope: Option<&Scope>,
    ) -> Result<Session, D1Error> {
        let apps = self.apps.lock().unwrap();
        // Check the Scope before disclosing whether the App can serve a query.
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        reach_app(scope, name, entry.managed_by.as_ref())?;
        let entry = live_in(&apps, name)?;
        self.refuse_while_closing()?;
        let roll = entry.roll_lock.clone().try_lock_owned().map_err(|_| {
            Error::Conflict(format!(
                "App {name} has a Roll or another exclusive operation in progress"
            ))
        })?;
        let node = entry
            .workerd
            .clone()
            .filter(|node| node.running())
            .ok_or_else(|| {
                D1Error::Unavailable(format!("App {name} has no running workerd Instance"))
            })?;
        Ok(Session {
            supervisor: self.clone(),
            node,
            cancelled: entry.operators.subscribe(),
            _roll: roll,
        })
    }
}

impl Session {
    pub(crate) async fn request(
        self,
        database: String,
        body: Option<Bytes>,
    ) -> Result<Value, D1Error> {
        // Once sent, SQL may run even if the HTTP caller disconnects. Keep
        // the Roll lock until the Operator answers or the request is fenced.
        tokio::spawn(async move { self.run(&database, body).await })
            .await
            .map_err(|error| Error::Internal(anyhow!("D1 Operator task failed: {error}")))?
    }

    async fn run(mut self, database: &str, body: Option<Bytes>) -> Result<Value, D1Error> {
        let request = match body {
            Some(body) => request(
                &self.node.operator_path,
                database,
                Method::POST,
                "query",
                Some(body),
            ),
            None => request(
                &self.node.operator_path,
                database,
                Method::GET,
                "migrations",
                None,
            ),
        };
        tokio::select! {
            biased;
            _ = self.supervisor.bucket.fence().cancelled() => Err(D1Error::Unavailable("organismd no longer holds the Bucket lease".into())),
            _ = self.supervisor.cleanup_stop.cancelled() => Err(D1Error::Unavailable("organismd is stopping".into())),
            _ = self.cancelled.wait_for(|cancelled| *cancelled) => Err(Error::Conflict("the App is being deleted".into()).into()),
            _ = self.node.exited() => Err(D1Error::Unavailable("the workerd Instance exited".into())),
            result = tokio::time::timeout(self.supervisor.roll_timeout, request) => {
                result.map_err(|_| D1Error::Unavailable("the D1 Operator request timed out; its SQL may have run".into()))?.map_err(Into::into)
            }
        }
    }
}

pub(super) async fn request(
    path: &Path,
    database: &str,
    method: Method,
    operation: &str,
    body: Option<Bytes>,
) -> Result<Value, Error> {
    let encoded = utf8_percent_encode(database, NON_ALPHANUMERIC);
    let uri = format!("/d1/{encoded}/{operation}");
    let socket = UnixStream::connect(path)
        .await
        .context("connect to workerd's Operator socket")
        .map_err(Error::Internal)?;
    let (status, bytes) = crate::http::request(socket, method, "operator", &uri, body)
        .await
        .context("request workerd's Operator socket")
        .map_err(Error::Internal)?;
    if status == StatusCode::NOT_FOUND {
        return Err(Error::NotFound(format!(
            "D1 database {database:?} is not bound by this Commit"
        )));
    }
    if !status.is_success() {
        return Err(Error::Internal(anyhow!(
            "workerd Operator answered {status}"
        )));
    }
    let result: Value = serde_json::from_slice(&bytes)
        .context("decode D1 reply")
        .map_err(Error::Internal)?;
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        return Err(Error::Invalid(format!("D1 database {database:?}: {error}")));
    }
    if !result.is_array() {
        return Err(Error::Internal(anyhow!(
            "workerd Operator returned no D1 results"
        )));
    }
    Ok(result)
}
