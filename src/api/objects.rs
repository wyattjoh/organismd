//! An App's Durable Objects, class by class.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, Query, Request, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::{Stream, StreamExt as _};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use super::stage::{Import, Uploads};
use super::{Stopping, ndjson, scope_of};
use crate::access::{Principal, Validity};
use crate::objects::plan::Options;
use crate::supervisor::{self, Supervisor, imports_dir};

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
    ndjson(received(body), validity)
}

fn received(body: mpsc::Receiver<Bytes>) -> impl Stream<Item = Result<Bytes, Infallible>> {
    futures::stream::unfold(body, |mut body| async {
        body.recv().await.map(|chunk| (Ok(chunk), body))
    })
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct ImportQuery {
    worker: Option<String>,
    /// Name lines come before the file, though there may be none.
    names: bool,
    skip_unnamed: bool,
    replace: bool,
    /// Report what the import would do, and change nothing.
    check: bool,
}

/// Takes the file, as src/objects.rs says, and answers once it has all of it:
/// what a check finds, and then how the import goes. Everything that is known
/// before is an error.
pub(super) async fn import(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Extension(validity): Extension<Validity>,
    Extension(uploads): Extension<Uploads>,
    Path((name, class)): Path<(String, String)>,
    request: Request,
) -> Response {
    let scope = scope_of(&principal);
    // As for an export.
    if let Err(refused) = supervisor.get_for(&name, scope) {
        return refused.into_response();
    }
    let Query(query) = match Query::<ImportQuery>::try_from_uri(request.uri()) {
        Ok(query) => query,
        Err(rejection) => {
            let why = format!("query: {}", rejection.body_text());
            return supervisor::Error::Invalid(why).into_response();
        }
    };
    let to = supervisor.import_destination(&name, &class, query.worker.as_deref(), scope);
    let to = match to.await {
        Ok(to) => to,
        Err(refused) => return refused.into_response(),
    };
    let (parts, body) = request.into_parts();
    let dir = imports_dir(supervisor.data_dir());
    let upload = uploads.take(
        &parts.headers,
        body,
        &dir,
        &to,
        query.names,
        stopping.clone(),
    );
    let upload = match upload.await {
        Ok(upload) => upload,
        Err(refused) => return refused.into_response(),
    };
    let (lines, checked) = mpsc::channel(4);
    let (importing, imported) = oneshot::channel();
    let import = Import {
        supervisor,
        principal,
        validity: validity.clone(),
        stopping,
        to,
        options: Options {
            names: query.names,
            skip_unnamed: query.skip_unnamed,
            replace: query.replace,
            check: query.check,
        },
    };
    tokio::spawn(import.run(upload, lines, importing));
    let imported = futures::stream::once(imported)
        .filter_map(|body| std::future::ready(body.ok()))
        .flat_map(received);
    ndjson(received(checked).chain(imported), validity)
}
