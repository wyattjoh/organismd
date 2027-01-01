//! What an import is admitted with: the class that its objects go to, found while
//! the App still serves, and then the file, once all of it is checked.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::super::operator::OperatorError;
use super::super::resources::ceiling_mb;
use super::super::{
    Entry, Error, Supervisor, busy, check_incarnation, live, live_in, not_found, present_in,
};
use super::class::Class;
use super::list;
use crate::access::{Scope, reach_app};
use crate::objects::Header;
use crate::objects::check::{Checked, shown};
use crate::objects::ids::Id;
use crate::objects::plan::{Options, Plan, same_key};

/// Where files wait to be imported, each in a file without a name, so none
/// outlives organismd. No Instance may read it.
pub(crate) fn imports_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("imports")
}

/// The bytes that organismd may still write to the disk of `dir`. A debug build
/// takes `ORGANISM_TEST_FREE_BYTES` instead, for tests that can't fill a disk.
pub(crate) fn free_space(dir: &Path) -> io::Result<u64> {
    if cfg!(debug_assertions)
        && let Ok(free) = std::env::var("ORGANISM_TEST_FREE_BYTES")
    {
        return free.parse().map_err(io::Error::other);
    }
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends with a zero byte, and `statvfs` fills `stat` when it answers 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stat.assume_init()
    };
    // Their types differ between platforms.
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    Ok(free)
}

/// The App and class that an import is for, as they were before its file was
/// read. The App goes on meanwhile, so look both up again before it stops.
pub(crate) struct Destination {
    pub name: String,
    pub created: u64,
    pub(super) class: Class,
    /// The App's Ceiling, if anything enforces one.
    pub ceiling_mb: Option<u64>,
}

/// A file that is whole and checked, with its plan.
pub(crate) struct Staged {
    /// Starts with the file's header, as [`Checked`]'s offsets count.
    pub file: std::fs::File,
    pub checked: Checked,
    pub plan: Plan,
    pub options: Options,
}

impl Destination {
    /// The key that the IDs of the class's objects belong to.
    pub fn unique_key(&self) -> &str {
        &self.class.unique_key
    }

    /// Why no file with this header can go to the class. `named` says that the
    /// objects are found by their names, whatever the file's key.
    pub fn refuse(&self, header: &Header, named: bool) -> Result<(), Error> {
        let Self { name, class, .. } = self;
        let target = &class.id.class_name;
        if header.sqlite && !class.sqlite {
            return Err(Error::Conflict(format!(
                "the file's objects have SQLite storage, and class {target} of App {name} has none"
            )));
        }
        if named {
            return Ok(());
        }
        same_key(header, &class.unique_key)
            .map_err(|reason| Error::Conflict(format!("the file can't be imported: {reason}")))
    }

    /// How the class differs from the file's in what may matter to its code.
    pub fn notices(&self, header: &Header) -> Vec<String> {
        let class = &self.class;
        let mut notices = Vec::new();
        if header.compatibility_date != class.compatibility_date {
            notices.push(format!(
                "the file's class has the compatibility date {}, and the App's has {}",
                shown(&header.compatibility_date),
                shown(&class.compatibility_date)
            ));
        }
        let sorted = |flags: &[String]| {
            let mut flags = flags.to_vec();
            flags.sort();
            flags
        };
        let (from, to) = (
            sorted(&header.compatibility_flags),
            sorted(&class.compatibility_flags),
        );
        if from != to {
            notices.push(format!(
                "the file's class has the compatibility flags {}, and the App's has {}",
                shown(&from.join(" ")),
                shown(&to.join(" "))
            ));
        }
        notices
    }
}

impl Supervisor {
    /// The Ceiling that an Instance of the App would get now. Without a cgroup
    /// there is none to stay under.
    pub(super) fn enforced_ceiling(
        &self,
        apps: &BTreeMap<String, Entry>,
        entry: &Entry,
    ) -> Result<Option<u64>, Error> {
        (self.cgroup_parent.as_ref())
            .map(|_| ceiling_mb(&self.budget, &live(apps).collect::<Vec<_>>(), &entry.app))
            .transpose()
            .map_err(Error::Conflict)
    }

    /// Finds what an import is for. Refuses what can be refused before its file
    /// is read, but lets an App through that an import left stopped: whether
    /// this is the same one is known only from the file.
    pub(crate) async fn import_destination(
        &self,
        name: &str,
        class: &str,
        worker: Option<&str>,
        scope: Option<&Scope>,
    ) -> Result<Destination, OperatorError> {
        let (record, deployed, ceiling_mb) = {
            let apps = self.apps.lock().unwrap();
            // Check Scope before disclosing the App's state.
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            reach_app(scope, name, entry.managed_by.as_ref())?;
            let copy = entry.copying.as_ref();
            let entry = match copy.and_then(|copy| copy.refusal(name)) {
                Some(_) => present_in(&apps, name)?,
                None => live_in(&apps, name)?,
            };
            let deployed = entry.deployed.clone().filter(|_| entry.is_workerd());
            let deployed = deployed.ok_or_else(|| {
                Error::Conflict(format!("App {name} has no Commit to import objects for"))
            })?;
            if entry.roll_lock.try_lock().is_err() {
                return Err(busy(name).into());
            }
            let ceiling = self.enforced_ceiling(&apps, entry)?;
            (entry.record(), deployed, ceiling)
        };
        let class = self.class_to_copy(&record, &deployed, class, worker);
        Ok(Destination {
            name: name.to_owned(),
            created: record.created,
            class: class.await?,
            ceiling_mb,
        })
    }

    /// Refuses whoever no longer reaches the App of an import, or whose App was
    /// deleted and made anew, since its file was read. Nothing may be told of
    /// the App before this, and it says nothing of a copy that runs.
    pub(crate) fn still_admits(
        &self,
        to: &Destination,
        scope: Option<&Scope>,
    ) -> Result<(), Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(&to.name).ok_or_else(|| not_found(&to.name))?;
        reach_app(scope, &to.name, entry.managed_by.as_ref())?;
        check_incarnation(&to.name, to.created, entry.created)
    }

    /// The objects of the class that the bucket has files of. One may hold
    /// nothing, and one that the App just made may be missing.
    pub(crate) async fn may_hold_data(&self, to: &Destination) -> anyhow::Result<HashSet<Id>> {
        let bucket = (self.storage.credentials()).prefix_bucket(&to.name, &self.bucket)?;
        let listed = list::objects(&bucket, &to.name, to.unique_key()).await?;
        (listed.keys())
            .map(|id| Id::parse(id).with_context(|| format!("{id:?} is no Durable Object ID")))
            .collect()
    }

    /// Why the App stays stopped after an import that failed, if it does.
    pub(crate) fn held_after_import(&self, name: &str, created: u64) -> Option<String> {
        self.copied_entry(name, created, |entry| {
            (entry.copying.as_ref()).and_then(|copy| copy.refusal(name))
        })
        .ok()
        .flatten()
    }

    /// The digest of the plan of the import that left the App stopped, if one
    /// did. Only an import with the same may go on.
    pub(crate) fn unfinished_import(&self, name: &str, created: u64) -> Option<String> {
        self.copied_entry(name, created, |entry| {
            let (_, writing) = entry.copying.as_ref()?.failed()?;
            Some(writing.plan.clone())
        })
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_config::ClassId;
    use crate::objects::FORMAT;

    fn destination(sqlite: bool) -> Destination {
        Destination {
            name: "shop".into(),
            created: 1,
            class: Class {
                id: ClassId::new("shop", "Room"),
                unique_key: "cells:v1:4:shop:Room".into(),
                sqlite,
                compatibility_date: "2026-09-01".into(),
                compatibility_flags: vec!["b".into(), "a".into()],
            },
            ceiling_mb: None,
        }
    }

    fn header(unique_key: &str, sqlite: bool) -> Header {
        Header {
            format: FORMAT,
            class: "Room".into(),
            unique_key: unique_key.into(),
            sqlite,
            compatibility_date: "2026-09-01".into(),
            compatibility_flags: vec!["a".into(), "b".into()],
            workerd: "1.20261229.1".into(),
            objects: 0,
        }
    }

    #[test]
    fn a_file_goes_to_its_own_key_or_by_name_and_to_sqlite_from_either() {
        let own = "cells:v1:4:shop:Room";
        for (key, from, to, named, refused) in [
            (own, true, true, false, None),
            (own, false, true, false, None),
            (own, false, false, false, None),
            (own, true, false, false, Some("has none")),
            (own, true, false, true, Some("has none")),
            ("other", true, true, false, Some("\"other\"")),
            ("other", true, true, true, None),
        ] {
            let result = destination(to).refuse(&header(key, from), named);
            match (result, refused) {
                (Ok(()), None) => {}
                (Err(Error::Conflict(why)), Some(part)) => {
                    assert!(why.contains(part), "{why}");
                }
                _ => panic!("{key}, {from}, {to}, {named}"),
            }
        }
    }

    #[test]
    fn another_date_or_other_flags_are_noticed_in_any_order() {
        let to = destination(true);
        let mut header = header("cells:v1:4:shop:Room", true);
        assert!(to.notices(&header).is_empty());
        header.compatibility_date = "2026-01-01".into();
        header.compatibility_flags.pop();
        let notices = to.notices(&header);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("2026-01-01"), "{notices:?}");
        assert!(notices[1].contains("\"a b\""), "{notices:?}");
    }
}
