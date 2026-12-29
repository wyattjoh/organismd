//! D1 management requests use the acknowledged Instance's private socket.

use std::path::Path;

use anyhow::{Context, anyhow};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use tokio::net::UnixStream;

use super::Error;
use super::operator::{OperatorError, Session};

/// The most bytes of one reply from the D1 Operator that organismd reads. The
/// Instance writes the reply, so it must not decide how much memory the shared
/// daemon spends on it.
const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;

pub(super) enum QueryError {
    Reply(Error),
    /// The request may have reached workerd, but no complete reply came back.
    Unanswered(anyhow::Error),
}

impl QueryError {
    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Reply(error) => error,
            Self::Unanswered(error) => Error::Internal(error),
        }
    }
}

impl Session {
    pub(crate) async fn d1_request(
        self,
        database: String,
        body: Option<Bytes>,
    ) -> Result<Value, OperatorError> {
        // Once sent, SQL may run even if the HTTP caller disconnects. Keep
        // the Roll lock until the Operator answers or the request is fenced.
        tokio::spawn(async move { self.run(&database, body).await })
            .await
            .map_err(|error| Error::Internal(anyhow!("D1 Operator task failed: {error}")))?
    }

    async fn run(mut self, database: &str, body: Option<Bytes>) -> Result<Value, OperatorError> {
        let writes_sql = body.is_some();
        let request = match body {
            Some(body) => request(
                &self.instance.operator_path,
                database,
                Method::POST,
                "query",
                Some(body),
            ),
            None => request(
                &self.instance.operator_path,
                database,
                Method::GET,
                "migrations",
                None,
            ),
        };
        let deleting = async {
            let _ = self.cancelled.wait_for(|cancelled| *cancelled).await;
        };
        tokio::select! {
            biased;
            _ = self.supervisor.bucket.fence().cancelled() => Err(OperatorError::Unavailable("organismd no longer holds the Bucket lease".into())),
            _ = self.supervisor.cleanup_stop.cancelled() => Err(OperatorError::Unavailable("organismd is stopping".into())),
            _ = deleting => {
                if writes_sql { self.instance.stop().await; }
                Err(Error::Conflict("the App is being deleted".into()).into())
            },
            _ = self.instance.exited() => Err(OperatorError::Unavailable("the workerd Instance exited".into())),
            result = tokio::time::timeout(self.supervisor.roll_timeout, request) => {
                match result {
                    Ok(Ok(reply)) => Ok(reply),
                    Ok(Err(QueryError::Reply(error))) => Err(error.into()),
                    Ok(Err(QueryError::Unanswered(error))) => {
                        if writes_sql { self.instance.stop().await; }
                        Err(Error::Internal(error).into())
                    }
                    Err(_) => {
                        // Dropping the client future does not cancel SQL in
                        // workerd. Reap before giving up our Roll exclusion.
                        if writes_sql { self.instance.stop().await; }
                        Err(OperatorError::Unavailable("the D1 Operator request timed out; its SQL may have run".into()))
                    }
                }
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
) -> Result<Value, QueryError> {
    let encoded = utf8_percent_encode(database, NON_ALPHANUMERIC);
    let uri = format!("/d1/{encoded}/{operation}");
    let socket = UnixStream::connect(path)
        .await
        .context("connect to workerd's Operator socket")
        .map_err(|error| QueryError::Reply(Error::Internal(error)))?;
    let (status, bytes) =
        crate::http::request_limited(socket, method, "operator", &uri, body, MAX_REPLY_BYTES)
            .await
            .context("request workerd's Operator socket")
            .map_err(QueryError::Unanswered)?;
    // The Instance did answer, so this is a refusal of the reply, not a lost
    // one: the Instance is left running.
    let Some(bytes) = bytes else {
        return Err(QueryError::Reply(Error::Invalid(format!(
            "D1 database {database:?}: the reply is over the limit of {} MiB; its SQL may have run",
            MAX_REPLY_BYTES / (1024 * 1024)
        ))));
    };
    decode_reply(database, status, &bytes).map_err(QueryError::Reply)
}

fn decode_reply(database: &str, status: StatusCode, bytes: &[u8]) -> Result<Value, Error> {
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
    let result: Value = serde_json::from_slice(bytes)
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
