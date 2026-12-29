//! Bounds how long a TCP request's body may take: each wait for more of it,
//! the whole of it, and never past the API token that opened the request.

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use futures::future::BoxFuture;
use hyper::body::{Frame, SizeHint};
use tokio::time::{Sleep, sleep};

use crate::access::{self, Validity};

/// How long a body may go without sending anything while organismd waits.
const IDLE: Duration = Duration::from_secs(30);
/// How long a whole body may take, enough for the largest Artifact over a
/// slow uplink.
const TOTAL: Duration = Duration::from_secs(600);

/// Why a body was cut short.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cut {
    /// The request's API token, by id, was revoked or expired.
    Ended(String),
    /// It took too long.
    Late,
}

/// Whether, and why, a guarded body was cut short.
pub(super) struct Outcome(Arc<OnceLock<Cut>>);

impl Outcome {
    /// `response`, or, when it reports a failure and the body was cut
    /// short, the refusal saying why: no handler acts on part of a body.
    pub(super) fn explain(&self, response: Response) -> Response {
        if response.status().is_success() {
            return response;
        }
        match self.0.get() {
            Some(Cut::Ended(id)) => access::ended_token(id).into_response(),
            Some(Cut::Late) => super::error(
                StatusCode::REQUEST_TIMEOUT,
                "timed out reading the request body".into(),
            ),
            None => response,
        }
    }
}

/// `request` with its body cut short at the deadlines above or once
/// `validity` ends.
pub(super) fn guard(request: Request, validity: Validity) -> (Request, Outcome) {
    let cut = Arc::new(OnceLock::new());
    let outcome = Outcome(cut.clone());
    let request = request.map(|body| Body::new(Guarded::new(body, validity, cut, IDLE, TOTAL)));
    (request, outcome)
}

struct Guarded {
    body: Body,
    ended: BoxFuture<'static, String>,
    total: Pin<Box<Sleep>>,
    idle: Duration,
    /// Set while organismd waits for more of the body, so a slow reader of
    /// it never counts.
    waiting: Option<Pin<Box<Sleep>>>,
    cut: Arc<OnceLock<Cut>>,
}

impl Guarded {
    fn new(
        body: Body,
        validity: Validity,
        cut: Arc<OnceLock<Cut>>,
        idle: Duration,
        total: Duration,
    ) -> Self {
        Self {
            body,
            ended: Box::pin(validity.ended()),
            total: Box::pin(sleep(total)),
            idle,
            waiting: None,
            cut,
        }
    }

    fn cut_short(&self, cut: Cut) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let cut = self.cut.get_or_init(|| cut);
        let why = format!("the request body was cut short: {cut:?}");
        Poll::Ready(Some(Err(axum::Error::new(std::io::Error::other(why)))))
    }
}

impl HttpBody for Guarded {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        // A finished future may not be polled again.
        if let Some(cut) = this.cut.get().cloned() {
            return this.cut_short(cut);
        }
        if let Poll::Ready(id) = this.ended.as_mut().poll(context) {
            return this.cut_short(Cut::Ended(id));
        }
        if this.total.as_mut().poll(context).is_ready() {
            return this.cut_short(Cut::Late);
        }
        if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(context) {
            this.waiting = None;
            return Poll::Ready(frame);
        }
        let idle = this.idle;
        let waiting = this.waiting.get_or_insert_with(|| Box::pin(sleep(idle)));
        if waiting.as_mut().poll(context).is_ready() {
            return this.cut_short(Cut::Late);
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;
    use http_body_util::BodyExt as _;

    use super::*;

    /// Reads a body sending `chunks` chunks `gap` apart, and answers its
    /// length, or why it was cut short.
    async fn read(chunks: usize, gap: u64, idle: u64, total: u64) -> Result<usize, Cut> {
        let gap = Duration::from_millis(gap);
        let stream = futures::stream::iter(0..chunks).then(move |_| async move {
            sleep(gap).await;
            Ok::<_, std::io::Error>(Bytes::from_static(b"x"))
        });
        let cut = Arc::new(OnceLock::new());
        let guarded = Guarded::new(
            Body::from_stream(stream),
            Validity::default(),
            cut.clone(),
            Duration::from_millis(idle),
            Duration::from_millis(total),
        );
        match guarded.collect().await {
            Ok(body) => Ok(body.to_bytes().len()),
            Err(_) => Err(cut.get().cloned().expect("says why")),
        }
    }

    #[tokio::test]
    async fn a_body_is_bounded_by_its_pauses_and_as_a_whole() {
        // Each wait is short, though together they outlast the idle limit.
        assert_eq!(read(10, 50, 400, 10_000).await, Ok(10));
        assert_eq!(read(1, 2_000, 100, 10_000).await, Err(Cut::Late));
        assert_eq!(read(1_000, 10, 5_000, 200).await, Err(Cut::Late));
    }
}
