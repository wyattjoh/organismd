//! The export of a class: a copier reads its objects out, every one inspected
//! first for the exact count that the file starts with.

use std::sync::Arc;

use axum::http::StatusCode;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use super::super::Supervisor;
use super::super::operator::OperatorError;
use super::Phase;
use super::class::Class;
use super::facets::refuse_facets;
use super::run::{
    Admission, COPIER_IDLE, Copy, Ended, PROGRESS_INTERVAL, Work, answer, gone, malformed, refused,
    silent,
};
use crate::access::{Scope, Validity};
use crate::app_config::ClassId;
use crate::objects::{self, Kind, Lines, ObjectEnd, Piece, Tally};
use crate::registry::CopyOperation;
use crate::workerd;

impl Supervisor {
    /// Stops App `name`, and sends the export of its class `class` as it is
    /// read, control lines between its own. Everything that can be refused
    /// while the App still serves is an error.
    pub(crate) async fn export_objects(
        self: &Arc<Self>,
        name: &str,
        class: &str,
        worker: Option<&str>,
        scope: Option<&Scope>,
        validity: Validity,
        stopping: watch::Receiver<bool>,
    ) -> Result<mpsc::Receiver<Bytes>, OperatorError> {
        // Until the Artifacts say which Worker has it.
        let id = ClassId::new(worker.unwrap_or(name), class);
        let export = Admission::New(id, CopyOperation::Export);
        let (copy, sent) = self.admit_copy(name, export, scope, validity, stopping)?;
        copy.start(class, worker, Export::default()).await?;
        Ok(sent)
    }
}

/// What the file holds so far.
#[derive(Default)]
struct Export {
    tally: Tally,
}

impl Work for Export {
    const NAME: &str = "export";

    async fn run(&mut self, copy: &mut Copy, class: &Class) -> Result<(), Ended> {
        let listed = copy.open(class).await?;
        let ids: Vec<_> = listed.keys().cloned().collect();

        copy.progress.objects = ids.len() as u64;
        copy.enter(Phase::Inspecting);
        refuse_facets(copy, class, &ids).await?;
        let mut kept = Vec::with_capacity(ids.len());
        for (id, bytes) in listed {
            copy.refresh(class).await?;
            copy.make_room(class, bytes).await?;
            if !inspect(copy, &id).await?.empty {
                kept.push((id, bytes));
            }
            copy.progress.objects_done += 1;
            copy.show();
        }

        copy.progress.objects = kept.len() as u64;
        copy.progress.objects_done = 0;
        copy.enter(Phase::Exporting);
        let header = objects::Header {
            format: objects::FORMAT,
            class: class.id.class_name.clone(),
            unique_key: class.unique_key.clone(),
            sqlite: class.sqlite,
            compatibility_date: class.compatibility_date.clone(),
            compatibility_flags: class.compatibility_flags.clone(),
            workerd: workerd::version().to_owned(),
            objects: kept.len() as u64,
        };
        let header = objects::line(&header).map_err(anyhow::Error::from)?;
        self.tally.bytes(&header);
        copy.send(header.into()).await?;
        for (id, bytes) in &kept {
            copy.refresh(class).await?;
            copy.make_room(class, *bytes).await?;
            self.object(copy, id).await?;
            copy.progress.objects_done += 1;
            copy.show();
        }
        let end = std::mem::take(&mut self.tally).end();
        let end = objects::line(&end).map_err(anyhow::Error::from)?;
        copy.send(end.into()).await
    }
}

impl Export {
    /// Sends the object's lines.
    async fn object(&mut self, copy: &mut Copy, id: &str) -> Result<(), Ended> {
        let (status, mut body) = copy.ask("export", id, Bytes::new(), COPIER_IDLE).await?;
        if status == StatusCode::NO_CONTENT {
            return Err(Ended::failed(format!(
                "object {id} held data when it was inspected, and now holds none"
            )));
        }
        let malformed = |why: &str| malformed(id, why);
        let mut lines = Lines::default();
        let mut whole = false;
        loop {
            let copier = copy.copier();
            let frame = async {
                tokio::select! {
                    biased;
                    frame = body.frame() => Ok(frame),
                    () = tokio::time::sleep(COPIER_IDLE) => Err(silent(id, COPIER_IDLE)),
                }
            };
            let Some(frame) = copy.until(frame).await?? else {
                break;
            };
            let Ok(frame) = frame else {
                return Err(gone(&copier, id).await);
            };
            let Ok(chunk) = frame.into_data() else {
                continue;
            };
            let mut rest = &chunk[..];
            let mut sent = Vec::with_capacity(chunk.len());
            while let Some(piece) =
                (lines.next(&mut rest)).map_err(|error| malformed(&error.to_string()))?
            {
                if whole {
                    return Err(malformed("more than the object"));
                }
                match piece {
                    Piece::Bytes(bytes) => {
                        self.tally.bytes(bytes);
                        sent.extend_from_slice(bytes);
                    }
                    Piece::Record(Kind::ObjectEnd, line) => {
                        let end: ObjectEnd =
                            objects::parse(line).map_err(|error| malformed(&error.to_string()))?;
                        if end.id != id {
                            return Err(malformed("another object"));
                        }
                        self.tally.object(&end);
                        self.tally.bytes(line);
                        sent.extend_from_slice(line);
                        whole = true;
                    }
                    Piece::Record(Kind::Control, line) => {
                        let error: Value =
                            objects::parse(line).map_err(|error| malformed(&error.to_string()))?;
                        // What came before it is for nothing.
                        return Err(match error["message"].as_str() {
                            Some(message) => refused("export", id, message),
                            None => malformed("a control line that is no error"),
                        });
                    }
                    Piece::Record(..) => return Err(malformed("a line that is organismd's")),
                }
                if copy.told.elapsed() >= PROGRESS_INTERVAL && sent.ends_with(b"\n") {
                    sent.extend_from_slice(&copy.tell());
                }
            }
            if !sent.is_empty() {
                let bytes = sent.len() as u64;
                copy.send(sent.into()).await?;
                copy.progress.bytes += bytes;
            }
        }
        if !(whole && lines.between_lines()) {
            let copier = copy.copier();
            return Err(match copier.running() {
                true => malformed("only part of it"),
                false => gone(&copier, id).await,
            });
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Inspected {
    /// Whether the object holds nothing.
    pub empty: bool,
    /// The ID of the import that began to write it and didn't finish. Only a
    /// copier that writes tells.
    pub import: Option<String>,
}

pub(super) async fn inspect(copy: &mut Copy, id: &str) -> Result<Inspected, Ended> {
    let (status, body) = copy.ask("inspect", id, Bytes::new(), COPIER_IDLE).await?;
    if status != StatusCode::OK {
        return Err(Ended::failed(format!(
            "object {id}: the copier answered {status}"
        )));
    }
    let answer = copy.until(answer(id, body)).await??;
    serde_json::from_slice(&answer).map_err(|error| malformed(id, &error.to_string()))
}
