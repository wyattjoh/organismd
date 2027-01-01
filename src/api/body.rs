//! Bounds how long a TCP request's body may take: each wait for more of it,
//! the whole of it, and never past the API token that opened the request.
//! Takes what is left of an upload that was answered before its end.

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, HttpBody};
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use futures::future::BoxFuture;
use http_body_util::BodyExt as _;
use hyper::body::{Frame, SizeHint};
use tokio::sync::watch;
use tokio::time::{Sleep, sleep};

use super::Stopping;
use crate::access::{self, Validity};

/// How long a body may go without sending anything while organismd waits.
pub(super) const IDLE: Duration = Duration::from_secs(30);
/// How long a whole body may take, enough for the largest Artifact over a
/// slow uplink.
const TOTAL: Duration = Duration::from_secs(600);
/// The route whose body may be of any size, and so take any time.
const UPLOAD: &str = "/apps/{name}/durable-objects/{class}/import";
/// How long an upload is still read once it was answered, and how long while
/// organismd stops.
const LINGER: Duration = Duration::from_secs(10);
const LINGER_STOPPING: Duration = Duration::from_secs(1);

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
    let total = (!is_upload(&request)).then_some(TOTAL);
    let request = request.map(|body| Body::new(Guarded::new(body, validity, cut, IDLE, total)));
    (request, outcome)
}

fn is_upload(request: &Request) -> bool {
    let matched = request.extensions().get::<MatchedPath>();
    matched.is_some_and(|path| path.as_str() == UPLOAD)
}

/// `request`, whose body is read on for a while should an upload be answered
/// before its end. Otherwise the connection would be reset under a client that
/// still sends, which can lose it the answer.
pub(super) fn linger(request: Request) -> Request {
    if !is_upload(&request) {
        return request;
    }
    let stopping = (request.extensions().get()).map(|Stopping(stopping)| stopping.clone());
    request.map(|body| {
        Body::new(Lingering {
            body,
            ended: false,
            stopping,
        })
    })
}

struct Lingering {
    body: Body,
    /// Whether all of it was read, or it failed.
    ended: bool,
    stopping: Option<watch::Receiver<bool>>,
}

impl HttpBody for Lingering {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(context);
        self.ended |= matches!(frame, Poll::Ready(None | Some(Err(_))));
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Lingering {
    fn drop(&mut self) {
        if self.ended || self.body.is_end_stream() {
            return;
        }
        let mut body = std::mem::take(&mut self.body);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let stopping = self.stopping.take();
        let stopped = async move {
            match stopping {
                Some(mut stopping) => _ = stopping.wait_for(|stopping| *stopping).await,
                None => std::future::pending().await,
            }
            sleep(LINGER_STOPPING).await;
        };
        runtime.spawn(async move {
            tokio::select! {
                () = async { while let Some(Ok(_)) = body.frame().await {} } => {}
                () = sleep(LINGER) => {}
                () = stopped => {}
            }
        });
    }
}

struct Guarded {
    body: Body,
    ended: BoxFuture<'static, String>,
    /// None for an upload.
    total: Option<Pin<Box<Sleep>>>,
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
        total: Option<Duration>,
    ) -> Self {
        Self {
            body,
            ended: Box::pin(validity.ended()),
            total: total.map(|total| Box::pin(sleep(total))),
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
        if let Some(total) = &mut this.total
            && total.as_mut().poll(context).is_ready()
        {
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

    use super::*;

    /// Reads a body sending `chunks` chunks `gap` apart, and answers its
    /// length, or why it was cut short.
    async fn read(
        chunks: usize,
        gap: u64,
        idle: u64,
        total: impl Into<Option<u64>>,
    ) -> Result<usize, Cut> {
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
            total.into().map(Duration::from_millis),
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
        // An upload has no limit but on its pauses.
        assert_eq!(read(10, 50, 400, None).await, Ok(10));
        assert_eq!(read(1, 2_000, 100, None).await, Err(Cut::Late));
    }

    #[tokio::test]
    async fn an_upload_that_was_answered_is_still_read() {
        let (sent, body) = tokio::sync::mpsc::channel::<Bytes>(1);
        let stream = futures::stream::unfold(body, |mut body| async {
            let chunk = body.recv().await?;
            Some((Ok::<_, std::io::Error>(chunk), body))
        });
        let mut body = Body::new(Lingering {
            body: Body::from_stream(stream),
            ended: false,
            stopping: None,
        });
        sent.send(Bytes::from_static(b"first")).await.unwrap();
        body.frame().await.unwrap().unwrap();
        drop(body);
        for _ in 0..10 {
            (sent.send(Bytes::from_static(b"more")).await).expect("it is still read");
        }
    }
}
