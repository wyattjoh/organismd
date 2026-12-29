//! Admission and a lifecycle hold shared by workerd Operator requests.

use std::io;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use http_body_util::BodyExt as _;
use hyper::header;
use tokio::net::UnixStream;
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot, watch};
use tokio::time::Instant;

use super::workerd_instance::WorkerdInstance;
use super::{Error, Supervisor, live_in, not_found};
use crate::access::{Scope, Validity, ended_token, reach_app};

pub(crate) enum OperatorError {
    Failure(Error),
    Unavailable(String),
}

impl From<Error> for OperatorError {
    fn from(error: Error) -> Self {
        Self::Failure(error)
    }
}

pub(crate) struct Session {
    pub(super) supervisor: Arc<Supervisor>,
    pub(super) instance: Arc<WorkerdInstance>,
    pub(super) cancelled: watch::Receiver<bool>,
    _roll: OwnedMutexGuard<()>,
}

impl Supervisor {
    pub(crate) fn operator_session(
        self: &Arc<Self>,
        name: &str,
        scope: Option<&Scope>,
    ) -> Result<Session, OperatorError> {
        let apps = self.apps.lock().unwrap();
        // Check Scope before disclosing the App's availability.
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        reach_app(scope, name, entry.managed_by.as_ref())?;
        let entry = live_in(&apps, name)?;
        self.refuse_while_closing()?;
        let busy = || {
            Error::Conflict(format!(
                "App {name} has a Roll or another exclusive operation in progress"
            ))
        };
        if entry.workerd_committing {
            return Err(busy().into());
        }
        let instance = entry
            .workerd
            .clone()
            .filter(|instance| instance.running())
            .ok_or_else(|| {
                OperatorError::Unavailable(format!("App {name} has no running workerd Instance"))
            })?;
        let roll = entry
            .roll_lock
            .clone()
            .try_lock_owned()
            .map_err(|_| busy())?;
        Ok(Session {
            supervisor: self.clone(),
            instance,
            cancelled: entry.operators.subscribe(),
            _roll: roll,
        })
    }
}

impl Session {
    pub(crate) fn deadline(&self) -> Instant {
        Instant::now() + self.supervisor.roll_timeout
    }

    pub(crate) async fn until<T>(
        &mut self,
        deadline: Instant,
        operation: impl Future<Output = T>,
    ) -> Result<T, OperatorError> {
        let deleting = async {
            let _ = self.cancelled.wait_for(|cancelled| *cancelled).await;
        };
        tokio::select! {
            biased;
            _ = self.supervisor.bucket.fence().cancelled() => Err(OperatorError::Unavailable("organismd no longer holds the Bucket lease".into())),
            _ = self.supervisor.cleanup_stop.cancelled() => Err(OperatorError::Unavailable("organismd is stopping".into())),
            _ = deleting => Err(Error::Conflict("the App is being deleted".into()).into()),
            _ = self.instance.exited() => Err(OperatorError::Unavailable("the workerd Instance exited".into())),
            result = tokio::time::timeout_at(deadline, operation) => result
                .map_err(|_| OperatorError::Unavailable("the Operator request timed out".into())),
        }
    }

    /// Sends `request` to the Operator. What only reads ends with
    /// `validity`, its reply cut short; what `writes` finishes, since it may
    /// already have applied.
    pub(crate) async fn forward(
        mut self,
        deadline: Instant,
        request: Request,
        writes: bool,
        validity: Validity,
    ) -> Result<Response, OperatorError> {
        // Connecting has no side effects; a failure before dispatch doesn't
        // need to reap a potentially healthy Instance.
        let path = self.instance.operator_path.clone();
        let socket = self
            .until(deadline, UnixStream::connect(path))
            .await?
            .map_err(|_| {
                OperatorError::Unavailable("the workerd Operator socket is unavailable".into())
            })?;
        let mut ended = Box::pin(validity.ended());
        let response = tokio::select! {
            id = &mut ended, if !writes => return Err(ended_token(&id).into()),
            response = self.until(deadline, crate::http::send_request(socket, request)) => response,
        };
        let response = match response {
            Ok(Ok(response)) => response,
            result => {
                // The Worker may still be applying a write after a dropped
                // socket. Reap it while the Roll hold is still in force.
                if writes {
                    self.instance.stop().await;
                }
                return match result {
                    Ok(Err(error)) => Err(Error::Internal(
                        error.context("request workerd's Operator socket"),
                    )
                    .into()),
                    Err(error) => Err(error),
                    Ok(Ok(_)) => unreachable!(),
                };
            }
        };
        let (mut parts, mut incoming) = response.into_parts();
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::TRANSFER_ENCODING);
        // A mutation's reply must finish even if the management caller drops
        // it. Reads can be cancelled immediately. Both remain deadline-bound.
        let (send, receive) = mpsc::channel(1);
        let (finish, done) = oneshot::channel();
        tokio::spawn(async move {
            let pump = async {
                while let Some(frame) = incoming.frame().await {
                    if let Ok(data) = frame.map_err(io::Error::other)?.into_data()
                        && !send.is_closed()
                    {
                        let _ = send.send(data).await;
                    }
                }
                Ok(())
            };
            let result = tokio::select! {
                _ = send.closed(), if !writes => Ok(Ok(())),
                id = &mut ended, if !writes => Ok(Err(io::Error::other(format!("API token {id} was revoked or expired")))),
                result = self.until(deadline, pump) => result,
            };
            let result =
                result.unwrap_or_else(|_| Err(io::Error::other("Operator response interrupted")));
            if writes && result.is_err() {
                self.instance.stop().await;
            }
            let _ = finish.send(result);
        });
        use futures::StreamExt as _;
        let body = Body::from_stream(
            futures::stream::unfold(receive, |mut rx| async {
                rx.recv().await.map(|data| (Ok(data), rx))
            })
            .chain(futures::stream::once(async move {
                done.await
                    .unwrap_or_else(|_| Err(io::Error::other("Operator response interrupted")))
                    .map(|()| bytes::Bytes::new())
            })),
        );
        Ok(Response::from_parts(parts, body))
    }
}
