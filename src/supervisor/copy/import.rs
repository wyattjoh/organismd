//! The import of a class: a copier tries what the file holds, looks whether its
//! objects are free, and only then writes them, one after the other.

use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;

use bytes::Bytes;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::task::block_in_place;

use super::super::operator::OperatorError;
use super::super::{Error, Supervisor};
use super::Phase;
use super::admit::{Destination, Staged};
use super::class::Class;
use super::export::inspect;
use super::facets::refuse_facets;
use super::run::{Admission, Asked, COPIER_IDLE, Copy, Ended, Work, control};
use crate::access::{Scope, Validity};
use crate::objects::check::{Failed, Object};
use crate::objects::memory;
use crate::objects::plan::{Reason, Refusal, Target};
use crate::objects::steps::Steps;
use crate::registry::Writing;

/// The most refusals that the client is told one by one.
const MAX_REFUSALS: u64 = 1000;
/// How much of the file is read at a time.
const READ: usize = 64 << 10;

impl Supervisor {
    /// Stops the App, and writes the objects of the file `staged`, which was
    /// checked and has no refusals. The receiver gets control lines only.
    /// Everything that can be refused while the App still serves is an error.
    pub(crate) async fn import_objects(
        self: &Arc<Self>,
        to: Destination,
        staged: Staged,
        scope: Option<&Scope>,
        validity: Validity,
        stopping: watch::Receiver<bool>,
    ) -> Result<mpsc::Receiver<Bytes>, OperatorError> {
        let Destination {
            name,
            created,
            class,
            ..
        } = to;
        let id = class.id.clone();
        let admission = Admission::Import {
            created,
            class: id.clone(),
            plan: staged.plan.digest.clone(),
        };
        let (copy, sent) = self.admit_copy(&name, admission, scope, validity, stopping)?;
        let import = Import {
            staged,
            class,
            external: 0,
        };
        (copy.start(&id.class_name, Some(&id.script), import)).await?;
        Ok(sent)
    }
}

struct Import {
    staged: Staged,
    /// As it was when the file was checked against it.
    class: Class,
    /// The most text of an object with external-content FTS5, as the App's
    /// Ceiling allows once it is admitted.
    external: u64,
}

impl Work for Import {
    const NAME: &str = "import";

    /// Commits and changes of memory went on while the file was sent.
    fn admit(&mut self, app: &str, class: &Class, ceiling_mb: Option<u64>) -> Result<(), Error> {
        if class.unique_key != self.class.unique_key || class.sqlite != self.class.sqlite {
            return Err(Error::Conflict(format!(
                "the Durable Object class {} of App {app} changed while the file was sent; import it again",
                class.id.class_name
            )));
        }
        // A copier that is killed for its memory halfway leaves the App held.
        if let Some(why) = self.staged.checked.over_ceiling(app, ceiling_mb) {
            return Err(Error::Conflict(why));
        }
        self.external = memory::external(ceiling_mb);
        Ok(())
    }

    async fn run(&mut self, copy: &mut Copy, class: &Class) -> Result<(), Ended> {
        let listed = copy.open(class).await?;
        let done = copy.repeats.unwrap_or(0);
        let targets = self.staged.plan.targets.get(done as usize..);
        let targets = targets.unwrap_or_default();
        let ids: Vec<_> = targets.iter().map(|target| target.id.to_string()).collect();
        refuse_facets(copy, class, &ids).await?;

        let mut refused = Refused(0);
        copy.progress.objects = targets.len() as u64;
        copy.enter(Phase::Rehearsing);
        self.rehearse(copy, class, targets, &mut refused).await?;
        // What a repeat finds in an object is the import's own, or was to be
        // replaced: no code of the App has run since.
        if !self.staged.options.replace && copy.repeats.is_none() {
            let listed: Vec<_> = (targets.iter())
                .filter_map(|target| {
                    let id = target.id.to_string();
                    let bytes = *listed.get(&id)?;
                    Some((target, id, bytes))
                })
                .collect();
            copy.progress.objects = listed.len() as u64;
            copy.progress.objects_done = 0;
            copy.enter(Phase::Inspecting);
            for (target, id, bytes) in &listed {
                copy.refresh(class).await?;
                // The file's size says nothing of what these hold.
                copy.make_room(class, *bytes).await?;
                if !is_empty(copy, id).await? {
                    let message = "it holds data, which only an import with --replace overwrites";
                    refused
                        .tell(copy, Reason::HoldsData, target, message)
                        .await?;
                }
                copy.progress.objects_done += 1;
                copy.show();
            }
        }
        refused.end()?;

        copy.begin_writing(Writing {
            plan: self.staged.plan.digest.clone(),
            objects: self.staged.plan.targets.len() as u64,
            done,
        })
        .await?;
        for target in targets {
            // What it holds is opened first.
            let held = listed.get(&target.id.to_string());
            let bytes = self.object(target).bytes.max(held.copied().unwrap_or(0));
            copy.refresh(class).await?;
            copy.make_room(class, bytes).await?;
            self.write(copy, class, target).await?;
            copy.wrote_object().await;
        }

        let (mut rows, mut keys) = (0, 0);
        for target in &self.staged.plan.targets {
            let object = self.object(target);
            (rows, keys) = (rows + object.rows, keys + object.keys);
        }
        copy.outcome = Some(json!({
            "control": "imported",
            "objects": self.staged.plan.targets.len(),
            "rows": rows,
            "keys": keys,
            "skipped": self.staged.plan.unnamed.len(),
        }));
        Ok(())
    }
}

impl Import {
    fn object(&self, target: &Target) -> &Object {
        &self.staged.checked.objects[target.object]
    }

    fn file(&self) -> BufReader<&File> {
        BufReader::with_capacity(READ, &self.staged.file)
    }

    /// Tries every schema and key-value entry, and tells the client of each
    /// that the class can't take.
    async fn rehearse(
        &self,
        copy: &mut Copy,
        class: &Class,
        targets: &[Target],
        refused: &mut Refused,
    ) -> Result<(), Ended> {
        let mut steps = Steps::new(&copy.id, self.external);
        for target in targets {
            let id = target.id.to_string();
            let rehearsed = steps.rehearse(self.object(target), self.file());
            let mut requests = rehearsed.map_err(|error| unread(error.into()))?;
            while let Some(body) = block_in_place(|| requests.next()).map_err(unread)? {
                copy.refresh(class).await?;
                match copy.ask("rehearse", &id, body.into(), COPIER_IDLE).await {
                    Ok(_) => {}
                    Err(ended) if ended.asked() == Some(Asked::Refused) => {
                        let fault = fault(ended.reason());
                        let reason =
                            match fault.starts_with("key ") || fault.starts_with("its keys") {
                                true => Reason::Value,
                                false => Reason::Schema,
                            };
                        refused.tell(copy, reason, target, fault).await?;
                    }
                    Err(ended) => return Err(ended),
                }
            }
            copy.progress.objects_done += 1;
            copy.show();
        }
        Ok(())
    }

    /// Writes the object, and once more from its start if the copier may have
    /// left a request half-way.
    async fn write(&self, copy: &mut Copy, class: &Class, target: &Target) -> Result<(), Ended> {
        match self.try_to_write(copy, class, target).await {
            Err(ended) if ended.asked() == Some(Asked::Unanswered) => {
                eprintln!(
                    "organismd: writing object {} of App {} once more, with another copier, since {}",
                    target.id,
                    copy.name,
                    ended.logged()
                );
                copy.replace(class).await?;
                self.try_to_write(copy, class, target).await
            }
            written => written,
        }
    }

    async fn try_to_write(
        &self,
        copy: &mut Copy,
        class: &Class,
        target: &Target,
    ) -> Result<(), Ended> {
        let id = target.id.to_string();
        // Asked first, as this may be asked again until the object opens.
        if !is_empty(copy, &id).await? {
            let _ = copy.ask("clear", &id, Bytes::new(), COPIER_IDLE).await?;
        }
        let mut steps = Steps::new(&copy.id, self.external);
        let written = steps.write(self.object(target), self.file());
        let mut requests = written.map_err(|error| unread(error.into()))?;
        while let Some(body) = block_in_place(|| requests.next()).map_err(unread)? {
            if copy.refresh(class).await? {
                is_empty(copy, &id).await?;
            }
            let bytes = body.len() as u64;
            let _ = copy.ask("write", &id, body.into(), COPIER_IDLE).await?;
            copy.wrote(bytes);
        }
        Ok(())
    }
}

/// How many refusals there are.
struct Refused(u64);

impl Refused {
    async fn tell(
        &mut self,
        copy: &mut Copy,
        reason: Reason,
        target: &Target,
        message: &str,
    ) -> Result<(), Ended> {
        self.0 += 1;
        if self.0 > MAX_REFUSALS {
            return Ok(());
        }
        let name = target.name.as_deref();
        let refusal = Refusal::new(reason, Some(target.id), name, message);
        copy.send(refusal_line(&refusal)).await
    }

    fn end(self) -> Result<(), Ended> {
        match self.0 {
            0 => Ok(()),
            1 => Err(Ended::failed("the import was refused for 1 reason")),
            count => Err(Ended::failed(format!(
                "the import was refused for {count} reasons"
            ))),
        }
    }
}

fn refusal_line(refusal: &Refusal) -> Bytes {
    let mut line = json!({
        "control": "refusal",
        "reason": refusal.reason,
        "message": refusal.message,
    });
    if let Some(id) = &refusal.id {
        line["id"] = id.to_string().into();
    }
    if let Some(name) = &refusal.name {
        line["name"] = (**name).into();
    }
    control(&line)
}

/// Whether the object holds nothing. One that can't be read holds something.
async fn is_empty(copy: &mut Copy, id: &str) -> Result<bool, Ended> {
    match inspect(copy, id).await {
        Err(ended) if ended.asked() == Some(Asked::Refused) => Ok(false),
        inspected => Ok(inspected?.empty),
    }
}

/// What the copier found fault with, without the object it was tried in.
fn fault(why: &str) -> &str {
    (why.strip_prefix("object "))
        .and_then(|rest| rest.split_once(": "))
        .map_or(why, |(_, fault)| fault)
}

fn unread(failed: Failed) -> Ended {
    Ended::told("the staged file can't be read", failed.to_string())
}
