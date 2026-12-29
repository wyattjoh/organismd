//! Typed storage routes on the management API; only the private Operator sees them.

use std::{io, sync::Arc};

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt as _;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

use crate::access::{Principal, Validity};
use crate::supervisor::{Supervisor, operator::OperatorError};

#[derive(Clone, Copy)]
pub(super) enum Route {
    KvKey,
    KvList,
    KvBulkGet,
    KvBulkPut,
    KvBulkDelete,
    R2Object,
    R2List,
    R2MultiDelete,
}

#[derive(Deserialize)]
pub(super) struct Target {
    name: String,
    namespace: Option<String>,
    bucket: Option<String>,
    key: Option<String>,
}

impl Route {
    fn path(self, target: &Target) -> String {
        let (kind, identity, operation) = match self {
            Self::KvKey => ("kv", &target.namespace, "keys"),
            Self::KvList => ("kv", &target.namespace, "list"),
            Self::KvBulkGet => ("kv", &target.namespace, "bulk/get"),
            Self::KvBulkPut => ("kv", &target.namespace, "bulk/put"),
            Self::KvBulkDelete => ("kv", &target.namespace, "bulk/delete"),
            Self::R2Object => ("r2", &target.bucket, "objects"),
            Self::R2List => ("r2", &target.bucket, "list"),
            Self::R2MultiDelete => ("r2", &target.bucket, "multi-delete"),
        };
        let identity = utf8_percent_encode(
            identity.as_deref().expect("route selects a resource"),
            NON_ALPHANUMERIC,
        );
        let mut uri = format!("/{kind}/{identity}/{operation}");
        if let Some(key) = &target.key {
            uri.push('/');
            uri.extend(utf8_percent_encode(key, NON_ALPHANUMERIC));
        }
        uri
    }
}

pub(super) async fn forward(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Extension(validity): Extension<Validity>,
    Extension(route): Extension<Route>,
    Path(target): Path<Target>,
    request: Request,
) -> Response {
    let mut session = match supervisor.operator_session(&target.name, super::scope_of(&principal)) {
        Ok(session) => session,
        Err(error) => return error.into_response(),
    };
    let mut uri = route.path(&target);
    if let Some(query) = request.uri().query() {
        uri.push('?');
        uri.push_str(query);
    }
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let writes = match route {
        Route::KvBulkGet => false,
        _ => matches!(method, Method::PUT | Method::POST | Method::DELETE),
    };
    let has_body = matches!(method, Method::PUT | Method::POST);
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "operator");
    for name in [
        header::CONTENT_TYPE,
        header::RANGE,
        header::HeaderName::from_static("cf-kv-metadata"),
    ] {
        if let Some(value) = parts.headers.get(&name) {
            builder = builder.header(name, value);
        }
    }
    let body = if has_body {
        let limit = supervisor.operator_max_body_bytes();
        let length = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|len| len.to_str().ok())
            .and_then(|len| len.parse::<u64>().ok());
        let staging = upload(body, length, limit);
        let (length, body) = match session.until(session.deadline(), staging).await {
            Ok(Ok(upload)) => upload,
            Ok(Err(error)) => return error.into_response(),
            Err(error) => return error.into_response(),
        };
        builder = builder.header(header::CONTENT_LENGTH, length);
        body
    } else {
        Body::empty()
    };
    let request = match builder.body(body) {
        Ok(request) => request,
        Err(_) => return super::error(StatusCode::BAD_REQUEST, "invalid Operator request".into()),
    };
    // A slow upload leaves the Instance its whole time to answer.
    let deadline = session.deadline();
    // Let a dispatched write finish even if the management caller goes away.
    // Only a complete reply or reaping the Instance lets a Roll follow it.
    match tokio::spawn(session.forward(deadline, request, writes, validity)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            OperatorError::from(crate::supervisor::Error::Internal(error.into())).into_response()
        }
    }
}

/// The whole of `body` and its length, refused past `limit`, as soon as a
/// declared `length` is.
async fn upload(
    mut body: Body,
    length: Option<u64>,
    limit: usize,
) -> Result<(u64, Body), UploadError> {
    let limit = limit as u64;
    if length.is_some_and(|length| length > limit) {
        return Err(UploadError::TooLarge);
    }
    // A client that leaves, or a token that ends, mid-upload must fail the
    // request before the Instance hears of it: a write cut short there reaps
    // the Instance. R2 needs an exact length too. Stage the body, whether it
    // declares its length (which hyper holds it to) or not, in an anonymous
    // file, never in RAM: it goes with the request.
    let mut file = tempfile::tempfile()
        .map(tokio::fs::File::from_std)
        .map_err(UploadError::Stage)?;
    let mut length = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| UploadError::Incomplete)?;
        if let Ok(bytes) = frame.into_data() {
            let count = bytes.len() as u64;
            if count > limit - length {
                return Err(UploadError::TooLarge);
            }
            file.write_all(&bytes).await.map_err(UploadError::Stage)?;
            length += count;
        }
    }
    file.rewind().await.map_err(UploadError::Stage)?;
    Ok((length, crate::http::reader_body(file)))
}

enum UploadError {
    TooLarge,
    Incomplete,
    Stage(io::Error),
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge => super::error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Operator body exceeds operator.maxBodyBytes".into(),
            ),
            Self::Incomplete => {
                super::error(StatusCode::BAD_REQUEST, "incomplete Operator body".into())
            }
            Self::Stage(error) => crate::supervisor::Error::Internal(
                anyhow::Error::from(error).context("stage Operator body"),
            )
            .into_response(),
        }
    }
}
