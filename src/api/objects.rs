//! An App's Durable Objects, class by class.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde::Deserialize;
use tokio::sync::mpsc;

use super::{Stopping, ndjson, scope_of};
use crate::access::{Principal, Validity};
use crate::supervisor::{self, Supervisor};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportQuery {
    /// The script of the class's Worker, which several may have.
    worker: Option<String>,
}

/// Stops the App and streams the class's objects, as src/objects.rs says.
pub(super) async fn export(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Extension(validity): Extension<Validity>,
    Path((name, class)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    let scope = scope_of(&principal);
    // As for the logs, a refused principal learns nothing from its query.
    if let Err(refused) = supervisor.get_for(&name, scope) {
        return refused.into_response();
    }
    let Query(ExportQuery { worker }) = match Query::try_from_uri(&uri) {
        Ok(query) => query,
        Err(rejection) => {
            let why = format!("query: {}", rejection.body_text());
            return supervisor::Error::Invalid(why).into_response();
        }
    };
    let body = (supervisor)
        .export_objects(
            &name,
            &class,
            worker.as_deref(),
            scope,
            validity.clone(),
            stopping,
        )
        .await;
    let body = match body {
        Ok(body) => body,
        Err(refused) => return refused.into_response(),
    };
    control_lines(body, validity)
}

/// Empties what a failed import left half written, and starts the App.
pub(super) async fn discard(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Extension(validity): Extension<Validity>,
    Path(name): Path<String>,
) -> Response {
    let discarded = (supervisor)
        .discard_import(&name, scope_of(&principal), validity.clone(), stopping)
        .await;
    match discarded {
        Ok(body) => control_lines(body, validity),
        Err(refused) => refused.into_response(),
    }
}

/// What a copy sends its client.
fn control_lines(body: mpsc::Receiver<Bytes>, validity: Validity) -> Response {
    let lines = futures::stream::unfold(body, |mut body| async {
        body.recv()
            .await
            .map(|chunk| (Ok::<_, Infallible>(chunk), body))
    });
    ndjson(lines, validity)
}
