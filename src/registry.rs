//! The Registry: one record per App under `_organism/apps/` in the bucket,
//! so a restarted daemon, or a fresh host, can rebuild the Organism from the
//! bucket alone (ADR 0006).

use anyhow::Context;
use futures::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutMode, UpdateVersion};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use std::collections::BTreeMap;

use crate::app::{App, ManagedBy};
use crate::app_config::ClassId;
use crate::bucket::Bucket;
use crate::outbound::policy::Destination;
use crate::supervisor::{CommitSecrets, CommitWorker};

/// `_` never appears in an App name, so no Prefix collides with this one.
const APPS: &str = "_organism/apps";

/// Which runtime owns an App. Missing values are legacy records and are never
/// treated as workerd records without an explicit migration.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Runtime {
    /// An explicitly classified legacy runtime during migration.
    ///
    /// Migration scaffolding. Exit: the celld deployment has cut over to workerd
    /// (ORG-191) and no Registry holds this record. Then delete the variant and its
    /// decode and refusal paths, with `tools/organism-migrate`.
    Celld,
    Workerd,
}

/// The layout of what an App has stored in the bucket (ADR 0032). A record
/// without one is in layout 1.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Layout {
    pub number: u32,
    /// Set while the stored data is being converted to that layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converting_to: Option<u32>,
}

impl Default for Layout {
    fn default() -> Self {
        Self::of(1)
    }
}

/// Why an App's layout can't be served.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutRefusal {
    /// A known layout older than the needed one, or a conversion left under
    /// way.
    Unconverted { layout: Layout, needed: u32 },
    /// A layout newer than this organismd knows, or none at all.
    Unknown { layout: Layout, needed: u32 },
}

impl Layout {
    /// Layout `number`, with no conversion under way.
    pub const fn of(number: u32) -> Self {
        Self {
            number,
            converting_to: None,
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether an organismd that needs `needed` knows this layout, and the one
    /// it is being converted to.
    pub fn known(self, needed: u32) -> bool {
        let known = 1..=needed;
        known.contains(&self.number) && self.converting_to.is_none_or(|to| known.contains(&to))
    }

    /// Whether data in this layout can be served where `needed` is needed.
    pub fn check(self, needed: u32) -> Result<(), LayoutRefusal> {
        let layout = self;
        if !self.known(needed) {
            Err(LayoutRefusal::Unknown { layout, needed })
        } else if self.number != needed || self.converting_to.is_some() {
            Err(LayoutRefusal::Unconverted { layout, needed })
        } else {
            Ok(())
        }
    }
}

impl LayoutRefusal {
    /// The reason, naming the App it keeps stopped.
    pub fn reason(self, app: &str) -> String {
        let (Self::Unconverted { layout, needed } | Self::Unknown { layout, needed }) = self;
        let mut stored = format!("layout {}", layout.number);
        if let Some(to) = layout.converting_to {
            stored.push_str(&format!(", converting to layout {to}"));
        }
        let why = match self {
            _ if matches!((layout.number, layout.converting_to), (1 | 2, Some(1))) => {
                "is only partly converted: the way back to layout 1 was cut short; stop organismd and finish it with `organismctl layout back`".to_string()
            }
            Self::Unconverted { .. } => format!(
                "has not been converted to layout {needed}, which this organismd needs and cannot convert to"
            ),
            Self::Unknown { .. } => format!(
                "is in a layout this organismd does not know (it needs layout {needed}); run an organismd that knows it"
            ),
        };
        format!(
            "App {app}'s stored data ({stored}) {why}; the App stays stopped and its data is left as it is"
        )
    }
}

/// One App's record.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub app: App,
    /// Runtime stamped when the App is created. `None` means a legacy record
    /// that requires the explicit INFRA-459 migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Runtime>,
    /// The layout of the App's stored data; every rewrite keeps it.
    #[serde(default, skip_serializing_if = "Layout::is_default")]
    pub layout: Layout,
    /// The stack and stage that manage the App, kept beside its `owner`.
    /// Set on create, and changed only by a takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<ManagedBy>,
    /// The owner the App had before its last takeover (a `PATCH` with
    /// `adopt`), if one took it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_owner: Option<String>,
    /// Durable Object namespace keys held by this App, including retired classes.
    /// Keys are assigned and updated together with the App Config's Version.
    #[serde(
        default,
        skip_serializing_if = "crate::app_config::ClassKeys::is_empty"
    )]
    pub class_keys: crate::app_config::ClassKeys,
    /// SQL capability belongs to the durable uniqueKey, even when its class is retired.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub sqlite_class_keys: std::collections::BTreeSet<String>,
    /// Immutable native binding set of the accepted workerd Commit; never values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_set: Option<crate::secrets::commit_sets::SetId>,
    /// The Version of the App's last Commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The Artifact the App's last Commit deployed as that Version; `None`
    /// when the Version was adopted from a legacy record instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Inputs to regenerate the last acknowledged App Config; `None` until first Commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed: Option<Deployed>,
    /// Why the D1 migrations of the App's first Commit failed: it kept the
    /// new Version, having no earlier Commit to roll back to, until a later
    /// Commit succeeds (ADR 0020).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_error: Option<String>,
    /// Identifies this incarnation of the App across restarts, so work begun
    /// for an App that was since deleted and created again never applies to
    /// the new one.
    #[serde(default)]
    pub created: u64,
    /// The generation of the App's Instance, which names it
    /// (`<app>.<generation>`) and its data directory. A Commit Roll advances
    /// it; a crash restart keeps it.
    pub generation: u64,
    /// The loopback public port of the App's Instance, so a restarted daemon
    /// starts the Instance on it again unless something else took it.
    pub port: u16,
    /// The first port of each address block the App holds, in address order
    /// (ADR 0035); empty while its Services proxy to `port`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub address_blocks: Vec<u16>,
    /// Whether the App's outbound calls go through its Outbound filter (ADR
    /// 0035), as its last Commit left it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outbound_filter: bool,
    /// The App's machine on the tailnet (ADR 0035), from its first Commit with
    /// `tailscale.appMachines` on
    /// until its delete; absent for an App whose Workers all have Services.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<Machine>,
    /// Set from before the App is stopped for a copy of a class's Durable
    /// Objects until no Instance that copies can run any more; every rewrite
    /// keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copying: Option<Copying>,
    /// A tombstone: the App's delete began, so a restarted daemon finishes
    /// it instead of starting the App's Instances against a half-deleted Prefix.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
    /// The App's delete finished. The record stays, so no Registry object
    /// ever becomes absent again once written, and a create abandoned in
    /// flight, conditional on the object's absence, can never land later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// Fresh on every write, so no write, not even one restoring an earlier
    /// record, recreates an earlier ETag that a write abandoned in flight
    /// could still match.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nonce: String,
    /// The version the record was read at, when [`Registry::load`] read it;
    /// never stored.
    #[serde(skip)]
    pub stored: Option<UpdateVersion>,
}

/// An App's machine, as its record holds it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Machine {
    /// Its name on the tailnet.
    pub name: String,
}

/// The copy an App is stopped for.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Copying {
    /// Random, so that a later writer knows its own mark.
    pub id: String,
    /// The class whose Durable Objects are copied.
    pub class: ClassId,
    pub operation: CopyOperation,
    /// Set before an import writes its first object. Without it the import
    /// changed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writing: Option<Writing>,
}

impl Copying {
    /// How far an import is that began to write, so that the App's objects may
    /// not all be whole.
    pub fn unfinished(&self) -> Option<&Writing> {
        match self.operation {
            CopyOperation::Export => None,
            CopyOperation::Import => self.writing.as_ref(),
        }
    }
}

/// An import that began to write.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Writing {
    /// A digest of the file, the objects it is written to and how: only the
    /// same import may go on.
    pub plan: String,
    /// How many objects the import writes.
    pub objects: u64,
    /// How many of them, in the order of the file, are whole at least.
    pub done: u64,
}

/// Which way the objects are copied, and so whether the App may start again
/// after a copy that was cut short.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyOperation {
    /// Only reads the App's data, which is whole whenever the copy ends.
    Export,
    /// Writes objects. Once it has begun ([`Copying::writing`]), the App may
    /// start only after it is complete or discarded.
    Import,
}

impl std::fmt::Display for CopyOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Export => "export",
            Self::Import => "import",
        })
    }
}

/// What one Commit deployed: its Workers in deploy order, a router last,
/// the vars it added to each, and (for legacy records) whether it
/// issued one. The token itself is never kept; a rollback issues a fresh
/// one.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Deployed {
    pub workers: Vec<CommitWorker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<CommitSecrets>,
    /// The script of the Worker that serves the Hosts naming no Worker,
    /// where every Worker deploys under its own script; `None` only in a
    /// legacy record, whose Primary Worker deployed under the App's name
    /// (REGISTRY-COMPAT (ADR 0013): make it required once no record lacks it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_script: Option<String>,
    /// The tags of the App's machine (ADR 0035), when the stack sets them for
    /// the whole App.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_tags: Option<Vec<String>>,
    /// The tailnet destinations the App may call, which its Outbound filter
    /// checks (ADR 0035).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outbound: Vec<Destination>,
}

impl Deployed {
    /// The tags the Primary Worker sets for its own address.
    pub fn primary_tags(&self) -> Option<&Vec<String>> {
        let script = self.default_script.as_ref()?;
        (self.workers.iter())
            .find(|worker| worker.script.as_ref() == Some(script))
            .and_then(|worker| worker.service.as_ref()?.tags.as_ref())
    }

    /// The tags of the App's machine: the App's own, else its Primary
    /// Worker's; `None` leaves them to `tailscale.appTags`.
    pub fn machine_tags(&self) -> Option<&Vec<String>> {
        self.app_tags.as_ref().or_else(|| self.primary_tags())
    }

    /// The Primary Worker's script, when that Worker has an address of its
    /// own on the tailnet.
    pub fn primary_address(&self) -> Option<&str> {
        self.addresses()
            .find(|script| Some(*script) == self.default_script.as_deref())
    }

    /// The script of each Worker with an address of its own on the tailnet,
    /// in the Commit's Worker order, which numbers the addresses. None for a
    /// legacy record, whose Services belong to the App.
    pub fn addresses(&self) -> impl Iterator<Item = &str> {
        (self.workers.iter())
            .filter(|worker| self.default_script.is_some() && worker.service.is_some())
            .filter_map(|worker| worker.script.as_deref())
    }
}

impl Record {
    /// Whether workerd owns the App; a legacy or unclassified record is not.
    pub fn is_workerd(&self) -> bool {
        self.runtime == Some(Runtime::Workerd)
    }

    fn encode(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).expect("a Registry record serializes")
    }
}

#[derive(Clone)]
pub struct Registry {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
}

impl Registry {
    /// The fence every bucket write of organismd's runs under.
    pub fn fence(&self) -> &CancellationToken {
        self.bucket.fence()
    }

    pub fn new(bucket: Bucket) -> Self {
        Self { bucket }
    }

    /// Writes the App's record, with a fresh nonce, only if the stored one
    /// is still `version`, or, with `None`, still the one read just before,
    /// and returns the new record's version. A write abandoned in flight that
    /// lands late then finds the record changed and fails instead of
    /// overwriting it.
    pub async fn put(
        &self,
        record: &Record,
        version: Option<UpdateVersion>,
    ) -> anyhow::Result<UpdateVersion> {
        let name = &record.app.name;
        let path = record_path(name);
        let body = Record {
            nonce: nonce()?,
            ..record.clone()
        }
        .encode();
        let written = async {
            let mode = match version {
                Some(version) => PutMode::Update(version),
                None => self.bucket.mode_for(&path).await?,
            };
            self.bucket.put_conditional(&path, body, mode).await
        };
        written
            .await
            .with_context(|| format!("write App {name} to the Registry"))
    }

    /// The App's record as stored, with its version. An unreadable record is
    /// not a vacant name.
    pub async fn get(&self, name: &str) -> anyhow::Result<Option<Record>> {
        let read = (self.bucket.get_versioned(&record_path(name)).await)
            .with_context(|| format!("read App {name} from the Registry"))?;
        read.map(|(body, version)| {
            let record: Record = serde_json::from_slice(&body).with_context(|| {
                format!("decode App {name} in the Registry; migrate or repair the existing record")
            })?;
            Ok(Record {
                stored: Some(version),
                ..record
            })
        })
        .transpose()
    }

    /// The name of every App with a record, readable or not, sorted.
    pub async fn names(&self) -> anyhow::Result<Vec<String>> {
        let records: Vec<_> = (self.bucket.store())
            .list(Some(&Path::from(APPS)))
            .try_collect()
            .await
            .context("list the Registry")?;
        let name = |path: &Path| Some(path.filename()?.strip_suffix(".json")?.to_string());
        let mut names: Vec<_> = (records.iter())
            .filter_map(|record| name(&record.location))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Every record in the Registry. A record that no longer reads as a valid
    /// App is reported and skipped, so one bad record can't keep the rest of
    /// the Organism down.
    pub async fn load(&self) -> anyhow::Result<Vec<Record>> {
        let store = self.bucket.store();
        let records: Vec<_> = store
            .list(Some(&Path::from(APPS)))
            .try_collect()
            .await
            .context("list the Registry")?;
        let mut apps = Vec::with_capacity(records.len());
        for record in records {
            let read = async {
                let read = store.get(&record.location).await?;
                let stored = UpdateVersion {
                    e_tag: read.meta.e_tag.clone(),
                    version: read.meta.version.clone(),
                };
                Ok::<_, object_store::Error>((read.bytes().await?, stored))
            };
            let (body, stored) = read
                .await
                .with_context(|| format!("read {}", record.location))?;
            let parsed = serde_json::from_slice::<Record>(&body)
                .map_err(|error| error.to_string())
                .and_then(|parsed| {
                    // A key organism now refuses is kept, with a warning.
                    let (app, warnings) = parsed.app.restored()?;
                    crate::app::log_warnings(&warnings);
                    match record_path(&app.name) == record.location {
                        true => Ok(Record {
                            app,
                            stored: Some(stored),
                            ..parsed
                        }),
                        false => Err(format!("it names App {}", app.name)),
                    }
                });
            match parsed {
                Ok(parsed) => apps.push(parsed),
                Err(error) => {
                    eprintln!(
                        "organismd: skipping Registry record {}: {error}",
                        record.location
                    );
                }
            }
        }
        Ok(apps)
    }
}

fn nonce() -> anyhow::Result<String> {
    let bytes = crate::token::random::<16>().context("generate a Registry record nonce")?;
    Ok(crate::token::hex(&bytes))
}

fn record_path(name: &str) -> Path {
    Path::from(format!("{APPS}/{name}.json"))
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn record(layout: Option<serde_json::Value>) -> serde_json::Result<Record> {
        let mut record = serde_json::json!({
            "app": { "name": "shop" }, "generation": 0, "port": 1
        });
        if let Some(layout) = layout {
            record["layout"] = layout;
        }
        serde_json::from_value(record)
    }

    #[test]
    fn a_record_without_a_layout_is_in_layout_1_and_is_written_without_one() {
        let record = record(None).unwrap();
        assert_eq!(record.layout, Layout::of(1));
        let written: serde_json::Value = serde_json::from_slice(&record.encode()).unwrap();
        assert!(written.get("layout").is_none(), "{written}");
    }

    #[test]
    fn a_record_without_a_copy_mark_loads_and_is_written_without_one() {
        let record = record(None).unwrap();
        assert_eq!(record.copying, None);
        let written: serde_json::Value = serde_json::from_slice(&record.encode()).unwrap();
        assert!(written.get("copying").is_none(), "{written}");
    }

    #[test]
    fn a_copy_mark_survives_a_rewrite_as_it_was_read() {
        let mark = serde_json::json!({
            "id": "0a", "class": { "script": "shop", "className": "Room" }, "operation": "export",
        });
        let marked = |mark: &serde_json::Value| {
            serde_json::from_value::<Record>(serde_json::json!({
                "app": { "name": "shop" }, "generation": 0, "port": 1, "copying": mark,
            }))
        };
        let record = marked(&mark).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&record.encode()).unwrap();
        assert_eq!(written["copying"], mark);
        // What a later organismd adds may say that the App must not start.
        for (key, value) in [("operation", "move"), ("other", "1")] {
            let mut unknown = mark.clone();
            unknown[key] = value.into();
            assert!(marked(&unknown).is_err(), "{unknown}");
        }

        let mut import = mark.clone();
        import["operation"] = "import".into();
        let unfinished = |mark: &serde_json::Value| {
            let record = marked(mark).unwrap();
            let written: serde_json::Value = serde_json::from_slice(&record.encode()).unwrap();
            assert_eq!(written["copying"], *mark);
            record.copying.unwrap().unfinished().cloned()
        };
        assert_eq!(unfinished(&import), None);
        import["writing"] = serde_json::json!({ "plan": "0b", "objects": 3, "done": 1 });
        let writing = Writing {
            plan: "0b".into(),
            objects: 3,
            done: 1,
        };
        assert_eq!(unfinished(&import), Some(writing));
        import["writing"]["other"] = 1.into();
        assert!(marked(&import).is_err());
    }

    #[test]
    fn a_commit_without_app_tags_restores_and_is_written_without_them() {
        let old = serde_json::json!({
            "workers": [{ "script": "shop", "artifact": "0", "service": { "tags": ["tag:shop"] } }],
            "vars": {},
            "defaultScript": "shop",
        });
        let mut deployed: Deployed = serde_json::from_value(old).unwrap();
        assert_eq!(deployed.app_tags, None);
        assert_eq!(deployed.machine_tags().unwrap(), &["tag:shop"]);
        let written = serde_json::to_value(&deployed).unwrap();
        assert!(written.get("appTags").is_none(), "{written}");
        deployed.app_tags = Some(vec!["tag:app".into()]);
        assert_eq!(deployed.machine_tags().unwrap(), &["tag:app"]);
    }

    #[test]
    fn a_layout_survives_a_rewrite_as_it_was_read() {
        for layout in [
            serde_json::json!({ "number": 2 }),
            serde_json::json!({ "number": 1, "convertingTo": 2 }),
        ] {
            let record = record(Some(layout.clone())).unwrap();
            let written: serde_json::Value = serde_json::from_slice(&record.encode()).unwrap();
            assert_eq!(written["layout"], layout);
        }
        assert!(record(Some(serde_json::json!({ "number": 1, "other": 1 }))).is_err());
    }

    #[test]
    fn where_layout_2_is_needed_a_record_without_one_is_not_converted_yet() {
        let unrecorded = record(None).unwrap().layout;
        assert_eq!(
            unrecorded.check(2),
            Err(LayoutRefusal::Unconverted {
                layout: unrecorded,
                needed: 2
            })
        );
        let reason = unrecorded.check(2).unwrap_err().reason("shop");
        assert!(reason.contains("has not been converted"), "{reason}");
        let recorded = record(Some(serde_json::json!({ "number": 2 }))).unwrap();
        assert_eq!(recorded.layout.check(2), Ok(()));
    }

    #[test]
    fn a_way_back_cut_short_is_told_from_a_layout_nobody_converts() {
        for (number, needed) in [(2, 1), (2, 2), (1, 1), (1, 2)] {
            let back = Layout {
                number,
                converting_to: Some(1),
            };
            let reason = back.check(needed).unwrap_err().reason("shop");
            assert!(
                reason.contains("back to layout 1 was cut short"),
                "{reason}"
            );
            assert!(reason.contains("organismctl layout back"), "{reason}");
        }
        let unknown = Layout {
            number: 3,
            converting_to: Some(2),
        };
        let unknown = unknown.check(2).unwrap_err().reason("shop");
        assert!(unknown.contains("does not know"), "{unknown}");
        let newer = Layout::of(2).check(1).unwrap_err().reason("shop");
        assert!(newer.contains("does not know"), "{newer}");
    }

    #[test]
    fn a_layout_is_known_up_to_the_needed_one_on_the_way_there_or_back() {
        let layout = |number, converting_to| Layout {
            number,
            converting_to,
        };
        for known in [layout(1, None), layout(1, Some(2)), layout(2, Some(1))] {
            assert!(known.known(2), "{known:?}");
        }
        for (unknown, needed) in [
            (layout(2, None), 1),
            (layout(1, Some(2)), 1),
            (layout(2, Some(1)), 1),
            (layout(3, None), 2),
            (layout(2, Some(3)), 2),
            (layout(0, None), 2),
        ] {
            assert!(!unknown.known(needed), "{unknown:?} for {needed}");
        }
    }

    #[test]
    fn only_the_needed_layout_with_no_conversion_is_served() {
        let converting = |number, to| Layout {
            number,
            converting_to: Some(to),
        };
        assert_eq!(Layout::of(1).check(1), Ok(()));
        assert_eq!(Layout::of(2).check(2), Ok(()));
        for (layout, needed) in [
            (Layout::of(1), 2),
            (converting(1, 2), 2),
            (converting(1, 1), 1),
        ] {
            assert_eq!(
                layout.check(needed),
                Err(LayoutRefusal::Unconverted { layout, needed })
            );
        }
        for (layout, needed) in [
            (Layout::of(0), 1),
            (Layout::of(2), 1),
            (converting(1, 2), 1),
        ] {
            assert_eq!(
                layout.check(needed),
                Err(LayoutRefusal::Unknown { layout, needed })
            );
        }
    }
}
