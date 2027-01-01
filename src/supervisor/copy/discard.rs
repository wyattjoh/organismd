//! The discard of a failed import: a copier empties the object that the import
//! left half written, and the App starts with the others as they are.

use std::sync::Arc;

use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use super::super::Supervisor;
use super::super::operator::OperatorError;
use super::Phase;
use super::class::Class;
use super::export::inspect;
use super::run::{Admission, COPIER_IDLE, Copy, Ended, Work, answer};
use crate::access::{Scope, Validity};

impl Supervisor {
    /// Ends the hold of App `name` after an import that failed. Its control
    /// lines come out of the channel, as for an export.
    pub(crate) async fn discard_import(
        self: &Arc<Self>,
        name: &str,
        scope: Option<&Scope>,
        validity: Validity,
        stopping: watch::Receiver<bool>,
    ) -> Result<mpsc::Receiver<Bytes>, OperatorError> {
        let (copy, sent) = self.admit_copy(name, Admission::Held, scope, validity, stopping)?;
        let class = copy.class.clone();
        copy.start(&class.class_name, Some(&class.script), Discard)
            .await?;
        Ok(sent)
    }
}

struct Discard;

impl Work for Discard {
    const NAME: &str = "discard of the import";

    async fn run(&mut self, copy: &mut Copy, class: &Class) -> Result<(), Ended> {
        let ids = copy.open(class).await?;

        copy.progress.objects = ids.len() as u64;
        copy.enter(Phase::Inspecting);
        let (mut marked, mut whole) = (Vec::new(), 0u64);
        for (id, bytes) in ids {
            copy.refresh(class).await?;
            copy.make_room(class, bytes).await?;
            let inspected = inspect(copy, &id).await?;
            // Another ID is no import's: the App keeps something there itself.
            if inspected.import.as_ref() == Some(&copy.id) {
                marked.push((id, bytes));
            } else if !inspected.empty {
                whole += 1;
            }
            copy.progress.objects_done += 1;
            copy.show();
        }

        copy.begin_emptying(marked.len() as u64)?;
        for (id, bytes) in &marked {
            copy.refresh(class).await?;
            copy.make_room(class, *bytes).await?;
            clear(copy, id).await?;
            copy.progress.objects_done += 1;
            copy.show();
        }
        copy.outcome = Some(json!({
            "control": "discarded", "emptied": marked.len(), "whole": whole,
        }));
        Ok(())
    }
}

/// Empties the object, its alarm and mark included.
async fn clear(copy: &mut Copy, id: &str) -> Result<(), Ended> {
    let (status, body) = copy.ask("clear", id, Bytes::new(), COPIER_IDLE).await?;
    if status != StatusCode::OK {
        return Err(Ended::failed(format!(
            "object {id}: the copier answered {status}"
        )));
    }
    copy.until(answer(id, body)).await??;
    Ok(())
}
