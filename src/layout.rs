//! Converts one App's stored data from layout 1, which workerd up to
//! 1.20261201.1 reads, to layout 2, of 1.20261229.1 (ADR 0032). The two
//! differ in two things below `<app>/v1/`:
//!
//! - who leads a Durable Object is in `do/<namespace>/<actor>/own.json` in
//!   layout 1 and in `leader.json` beside it in layout 2, in the same form;
//! - the alarm index is an entry for each alarm in `alarms/` in layout 1, and
//!   a database in `system/alarms/` in layout 2.
//!
//! Everything else, the objects' logs above all, stays as it is.
//!
//! The caller holds the App's Roll lock, and no Instance of the App runs. It
//! calls [`inspect`], records in the Registry that the App is converting,
//! calls [`convert`], records layout 2, starts the App, and then calls
//! [`delete_old_alarms`]. A run cut short anywhere is finished by a new one
//! that starts with [`inspect`] again.

mod alarms;
pub mod back;
pub mod facets;
mod log;
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use object_store::{PutMode, UpdateVersion};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::bucket::Bucket;
use crate::lease;
use crate::metrics::printable;
use alarms::{Id, Row};
use store::Store;

pub use store::Requests;

/// What a converted object's `own.json` holds. workerd of layout 1 can't
/// parse it, so it closes the connection. Without any `own.json` it would
/// start the object empty and take writes nobody sees again.
const RETIRED: &[u8] = br#"{"retired":"layout 2: this object is led through leader.json"}"#;

/// Where layout 2 keeps the alarm index, and the record that names its
/// session.
const INDEX: &str = "system/alarms";
const INDEX_LEADER: &str = "system/alarms/leader.json";
/// The converted index: the snapshot its first session starts from, and the
/// record of that session, which nobody leads.
const INDEX_SNAPSHOT: log::File = log::File {
    snapshot: true,
    session: 1,
    frame: 0,
};
const INDEX_RECORD: &[u8] = br#"{"node":"","epoch":1,"from":1}"#;

/// Requests in flight at once.
const CONCURRENCY: usize = 32;

/// The most one conversion keeps in memory: each object and alarm it keeps
/// counts its key's length, the listed size of what is read for it, and
/// [`OVERHEAD`]. The App writes all of them.
const MAX_KEPT: u64 = 256 << 20;

/// What keeping one object or alarm takes beside its key and body: the maps'
/// entries, its id a second time, its version.
const OVERHEAD: u64 = 512;

/// How many times an alarm's name is in memory while the new index is checked:
/// in the rows, the database, its snapshot, the replay and the rows read back.
const NAME_COPIES: u64 = 5;

/// The most keys kept at once of a listing the budget does not cover.
const MAX_KEYS: usize = 100_000;

/// The most times the old alarm index is listed to delete it.
const MAX_PASSES: usize = 100;

/// How far past its lease's end an Instance still counts as live: clocks
/// differ.
const CLOCK_SKEW_MS: u64 = 4_000;

/// How long to wait for the leases of an App's last Instances to end.
struct Wait {
    limit: Duration,
    interval: Duration,
}

const LEASE_WAIT: Wait = Wait {
    limit: Duration::from_secs(40),
    interval: Duration::from_secs(1),
};

#[derive(Debug)]
pub enum Error {
    /// The stored data is not what a conversion may touch. Another run ends
    /// the same. The reason is [`printable`], since `object_store` refuses only
    /// ASCII control characters in a key, and the App names its keys.
    Refused(String),
    /// Another run may succeed.
    Retry(anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::Retry(error) => f.write_str(&printable(&format!("{error:#}"))),
        }
    }
}

impl std::error::Error for Error {}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::Retry(error)
    }
}

/// What [`inspect`] found, for one [`convert`].
#[derive(Debug)]
pub struct Plan {
    objects: BTreeMap<Id, Object>,
    without_record: usize,
    alarms: Vec<Row>,
    entries_left_out: usize,
    requests: Requests,
}

/// An object with a record.
#[derive(Debug)]
struct Object {
    /// The record as stored, which `leader.json` gets byte for byte.
    record: Bytes,
    epoch: u64,
    state: State,
}

#[derive(Debug)]
enum State {
    /// `own.json` holds the record, at this version. `led` once a run cut
    /// short has written `leader.json` too.
    Owned { own: UpdateVersion, led: bool },
    /// A run cut short has converted it.
    Converted,
}

/// What a conversion did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The objects converted, by this run or one cut short before it.
    pub objects: usize,
    /// Object directories left alone because they hold no record: workerd
    /// treats such an object as absent in either layout.
    pub without_record: usize,
    /// The alarms in the new index.
    pub alarms: usize,
    /// Entries of the old index left out: their object has no record, or
    /// their key is none that workerd reads.
    pub entries_left_out: usize,
    /// The requests made, those of [`inspect`] included.
    pub requests: Requests,
}

/// workerd's record of who leads an object (`LeaderRecord` in its
/// `leadership.rs`, `OwnerRecord` before), which must hold all three.
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "node")]
    _node: String,
    epoch: u64,
    from: u64,
}

/// The part of an Instance's `nodes/<node>.json` that says how long it lives.
#[derive(Deserialize)]
struct Node {
    #[serde(rename = "node")]
    _node: String,
    expires_ms: u64,
}

/// The sizes of an object's two records, as listed.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listed {
    own: Option<u64>,
    leader: Option<u64>,
}

/// What a conversion has counted against the most it may keep.
struct Budget {
    limit: u64,
    used: u64,
}

impl Budget {
    /// What listing objects with these records again takes. Of objects the App
    /// has made since, the first one tells.
    fn of<'a>(records: impl Iterator<Item = (&'a Id, &'a Bytes)>) -> Self {
        let cost = records.map(|(id, record)| {
            let leader = Some(record.len() as u64);
            Listed { own: None, leader }.cost(id)
        });
        Self {
            limit: cost.sum(),
            used: 0,
        }
    }

    fn over(&self) -> bool {
        self.used > self.limit
    }

    fn check(&self, store: &Store<'_>) -> Result<()> {
        if !self.over() {
            return Ok(());
        }
        let limit = self.limit;
        refused(
            store,
            format!("its records and alarms take more than {limit} bytes to convert"),
        )
    }
}

fn refused<T>(app: &Store<'_>, why: impl fmt::Display) -> Result<T> {
    Err(Error::Refused(printable(&format!(
        "App {}'s stored data can't be converted to layout {}: {why}",
        app.app(),
        app.converts_to()
    ))))
}

/// Checks that App `app`'s stored data can be converted, and writes nothing.
/// `marked` once the Registry says that a conversion of it began: only then
/// may there be records of layout 2, left by a run cut short.
///
/// Waits up to 40 s for the leases of the App's last Instances to end.
pub async fn inspect(
    bucket: &Bucket,
    app: &str,
    marked: bool,
    stop: &CancellationToken,
) -> Result<Plan> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop);
    inspect_in(&store, marked, &LEASE_WAIT, MAX_KEPT).await
}

/// Converts App `app`'s stored data as `plan` found it, once the Registry
/// says that the conversion began.
pub async fn convert(
    bucket: &Bucket,
    app: &str,
    plan: Plan,
    stop: &CancellationToken,
) -> Result<Report> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop);
    convert_in(&store, plan).await
}

/// Deletes layout 1's alarm index, once the Registry says that App `app` is
/// in layout 2, and returns how many entries it had. workerd of layout 2
/// ignores them.
pub async fn delete_old_alarms(
    bucket: &Bucket,
    app: &str,
    stop: &CancellationToken,
) -> Result<usize> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop);
    delete_old_alarms_in(&store, MAX_KEYS).await
}

async fn inspect_in(store: &Store<'_>, marked: bool, wait: &Wait, budget: u64) -> Result<Plan> {
    wait_for_leases(store, wait).await?;
    let mut budget = Budget {
        limit: budget,
        used: 0,
    };
    let (listed, without_record) = list_objects(store, &mut budget).await?;
    budget.check(store)?;
    // A run cut short leaves two keys, so of three one tells.
    let mut index = Vec::new();
    store
        .list(INDEX, |key, _| {
            if index.len() < 3 {
                index.push(key.to_string());
            }
        })
        .await?;
    let newer = if marked {
        foreign_index(store, index).await?
    } else {
        let led = listed.iter().find(|(_, listed)| listed.leader.is_some());
        led.map(|(id, _)| key(id, "leader.json"))
            .or_else(|| index.into_iter().next())
    };
    if let Some(newer) = newer {
        return refused(
            store,
            format!("{newer} shows that a newer workerd already ran on it"),
        );
    }
    let (alarms, entries_left_out) = list_old_alarms(store, &listed, &mut budget).await?;
    budget.check(store)?;
    // Read every record and alarm before the first write, so that one that is refused
    // leaves the App as it was.
    let objects = listed.into_iter();
    let objects = each(objects.map(|(id, listed)| read_object(store, id, listed))).await?;
    let objects = objects.into_iter().collect();
    let alarms = read_old_alarms(store, &objects, alarms).await?;
    Ok(Plan {
        objects,
        without_record,
        alarms,
        entries_left_out,
        requests: store.requests(),
    })
}

/// The first of `index`, the keys of layout 2's alarm index, that no
/// conversion leaves: a run cut short leaves [`write_index`]'s two at most.
async fn foreign_index(store: &Store<'_>, index: Vec<String>) -> Result<Option<String>> {
    let snapshot = index_snapshot_key();
    for key in index {
        let ours = match key.as_str() {
            INDEX_LEADER => {
                (store.get(&key).await?).is_none_or(|(leader, _)| leader == INDEX_RECORD)
            }
            other => other == snapshot,
        };
        if !ours {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// Waits until no Instance's lease is valid.
async fn wait_for_leases(store: &Store<'_>, wait: &Wait) -> Result<()> {
    let deadline = tokio::time::Instant::now() + wait.limit;
    while let Some(live) = live_node(store).await? {
        let lease = match live {
            Live::Lease(key) => key,
            Live::Unclear(why) => return refused(store, why),
        };
        if tokio::time::Instant::now() >= deadline {
            Err(anyhow::anyhow!(
                "an Instance may still run: {lease} is a lease that has not ended"
            ))?;
        }
        store.sleep(wait.interval).await?;
    }
    Ok(())
}

/// Why an Instance of App `app` may still run, by the leases in `bucket`, or
/// `None` once none can. The reason is [`printable`].
pub async fn may_run(
    bucket: &Bucket,
    app: &str,
    stop: &CancellationToken,
) -> Result<Option<String>> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop);
    let live = live_node(&store).await?;
    Ok(live.map(|live| match live {
        Live::Lease(key) => printable(&format!("{key} is a lease that has not ended")),
        Live::Unclear(why) => printable(&why),
    }))
}

/// Why an Instance may still run.
enum Live {
    /// The key of a lease that is still valid.
    Lease(String),
    /// The leases don't tell.
    Unclear(String),
}

/// The first sign that an Instance may still run. What a lease holds is the
/// App's to write, so only its key is ever shown.
async fn live_node(store: &Store<'_>) -> Result<Option<Live>> {
    let mut keys = Vec::new();
    store
        .list("nodes", |key, _| {
            if key.ends_with(".json") && keys.len() <= MAX_KEYS {
                keys.push(key.to_string());
            }
        })
        .await?;
    if keys.len() > MAX_KEYS {
        let why = format!("nodes/ holds more than {MAX_KEYS} leases");
        return Ok(Some(Live::Unclear(why)));
    }
    for key in keys {
        // One deleted since the listing holds no lease.
        let Some((body, _)) = store.get(&key).await? else {
            continue;
        };
        let Ok(node) = serde_json::from_slice::<Node>(&body) else {
            let why = format!("{key} is no lease, so one may be valid");
            return Ok(Some(Live::Unclear(why)));
        };
        if node.expires_ms.saturating_add(CLOCK_SKEW_MS) > lease::now_ms() {
            return Ok(Some(Live::Lease(key)));
        }
    }
    Ok(None)
}

fn key((namespace, actor): &Id, name: &str) -> String {
    format!("do/{namespace}/{actor}/{name}")
}

/// Every object with a record, and how many object directories hold none.
/// Keeps and counts no more once `budget` is over.
async fn list_objects(
    store: &Store<'_>,
    budget: &mut Budget,
) -> Result<(BTreeMap<Id, Listed>, usize)> {
    let mut objects = BTreeMap::<Id, Listed>::new();
    // A listing has a directory's keys together, so those without a record
    // need no memory.
    let (mut directories, mut last) = (0_usize, None);
    store
        .list("do", |key, size| {
            let mut parts = key.splitn(4, '/').skip(1);
            let (Some(namespace), Some(actor), Some(name)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let id = (namespace.to_string(), actor.to_string());
            if last.as_ref() != Some(&id) {
                directories += 1;
                last = Some(id.clone());
            }
            if budget.over() || !matches!(name, "own.json" | "leader.json") {
                return;
            }
            let listed = objects.entry(id.clone()).or_default();
            let before = listed.cost(&id);
            match name {
                "own.json" => listed.own = Some(size),
                _ => listed.leader = Some(size),
            }
            budget.used = budget.used - before + listed.cost(&id);
        })
        .await?;
    let without_record = directories.saturating_sub(objects.len());
    Ok((objects, without_record))
}

impl Listed {
    /// What the object `id` counts against the budget, with its key and its
    /// record. A conversion cut short leaves the record in `leader.json`, so
    /// the next run counts the same.
    fn cost(&self, id: &Id) -> u64 {
        match self.leader.or(self.own) {
            None => 0,
            Some(size) => key(id, "own.json").len() as u64 + size + OVERHEAD,
        }
    }
}

fn epoch(record: &[u8]) -> Option<u64> {
    let record: Record = serde_json::from_slice(record).ok()?;
    Some(record.epoch)
}

/// Reads the records of the object `id`, listed as `listed`, and refuses any
/// that neither layout 1 nor a run cut short leaves.
async fn read_object(store: &Store<'_>, id: Id, listed: Listed) -> Result<(Id, Object)> {
    let (own_key, leader_key) = (key(&id, "own.json"), key(&id, "leader.json"));
    let Some(own_size) = listed.own else {
        return refused(store, format!("{leader_key} has no own.json beside it"));
    };
    let gone = |key: &str| anyhow::anyhow!("{key} was listed but is gone");
    let read = async |key: &str, size: u64| -> Result<(Bytes, UpdateVersion)> {
        let read = store.get_listed(key, size, store::MAX_RECORD).await?;
        Ok(read.ok_or_else(|| gone(key))?)
    };
    let (body, own) = read(&own_key, own_size).await?;
    let leader = match listed.leader {
        None => None,
        Some(size) => Some(read(&leader_key, size).await?),
    };
    let leader = leader.map(|(leader, _)| leader);
    if body == RETIRED {
        let Some(record) = leader else {
            return refused(
                store,
                format!("{own_key} is converted but {leader_key} is missing"),
            );
        };
        let Some(epoch) = epoch(&record) else {
            return refused(store, format!("{leader_key} is no leader record"));
        };
        let state = State::Converted;
        return Ok((
            id,
            Object {
                record,
                epoch,
                state,
            },
        ));
    }
    let Some(epoch) = epoch(&body) else {
        return refused(store, format!("{own_key} is no owner record"));
    };
    if leader.as_ref().is_some_and(|leader| *leader != body) {
        return refused(store, format!("{leader_key} differs from {own_key}"));
    }
    let state = State::Owned {
        own,
        led: leader.is_some(),
    };
    Ok((
        id,
        Object {
            record: body,
            epoch,
            state,
        },
    ))
}

async fn convert_in(store: &Store<'_>, plan: Plan) -> Result<Report> {
    store.count(plan.requests);
    let objects = &plan.objects;
    let tasks = objects.iter();
    each(tasks.map(|(id, object): (&Id, &Object)| convert_object(store, id, object))).await?;
    let (rows, size) = write_index(store, plan.alarms).await?;
    check(store, objects, &rows, size).await?;
    Ok(Report {
        objects: objects.len(),
        without_record: plan.without_record,
        alarms: rows.len(),
        entries_left_out: plan.entries_left_out,
        requests: store.requests(),
    })
}

/// Gives the object `id` its `leader.json`, and only then retires its
/// `own.json`, so that at any time one of them holds the record.
async fn convert_object(store: &Store<'_>, id: &Id, object: &Object) -> Result<()> {
    let State::Owned { own, led } = &object.state else {
        return Ok(());
    };
    let (own_key, leader_key) = (key(id, "own.json"), key(id, "leader.json"));
    let holds = async |key: &str, body: &[u8]| -> Result<bool> {
        let stored = store.get(key).await?;
        Ok(stored.is_some_and(|(stored, _)| stored == body))
    };
    let record = &object.record;
    if !led
        && !(store.put_if(&leader_key, record.clone(), PutMode::Create)).await?
        && !holds(&leader_key, record).await?
    {
        return refused(store, format!("{leader_key} differs from {own_key}"));
    }
    let unchanged = PutMode::Update(own.clone());
    if !(store.put_if(&own_key, Bytes::from_static(RETIRED), unchanged)).await?
        && !holds(&own_key, RETIRED).await?
    {
        return refused(store, format!("{own_key} changed during the conversion"));
    }
    Ok(())
}

/// What layout 1's index has of one object.
struct Alarm {
    due: u64,
    /// The earliest entry that carries the object's name in its body, and its
    /// listed size.
    named: Option<(u64, String, u64)>,
    /// What it counts against the budget.
    cost: u64,
}

/// The alarms of the objects `listed` in layout 1's index, each at the earliest
/// time any of its entries has, and how many entries were left out. Keeps no
/// more once `budget` is over.
async fn list_old_alarms(
    store: &Store<'_>,
    listed: &BTreeMap<Id, Listed>,
    budget: &mut Budget,
) -> Result<(BTreeMap<Id, Alarm>, usize)> {
    let mut alarms = BTreeMap::<Id, Alarm>::new();
    let mut left_out = 0;
    store
        .list("alarms", |key, size| {
            let entry = alarms::parse_entry(key).filter(|(id, _)| listed.contains_key(id));
            let Some((id, due)) = entry else {
                left_out += 1;
                return;
            };
            if budget.over() {
                return;
            }
            let alarm = alarms.entry(id).or_insert(Alarm {
                due,
                named: None,
                cost: 0,
            });
            alarm.due = alarm.due.min(due);
            let named = (size > 0).then(|| (due, key.to_string(), size));
            alarm.named = alarm.named.take().into_iter().chain(named).min();
            let cost = match &alarm.named {
                Some((_, key, size)) => key.len() as u64 + size * NAME_COPIES + OVERHEAD,
                // Any of its entries: they are as long as each other, or nearly.
                None if alarm.cost == 0 => key.len() as u64 + OVERHEAD,
                None => alarm.cost,
            };
            budget.used = budget.used - alarm.cost + cost;
            alarm.cost = cost;
        })
        .await?;
    Ok((alarms, left_out))
}

/// Reads the names of `alarms`, and gives each its object's epoch.
async fn read_old_alarms(
    store: &Store<'_>,
    objects: &BTreeMap<Id, Object>,
    alarms: BTreeMap<Id, Alarm>,
) -> Result<Vec<Row>> {
    let rows = alarms.into_iter().map(|(id, alarm)| async move {
        let name = match &alarm.named {
            None => None,
            Some((_, key, size)) => {
                let entry = store.get_listed(key, *size, store::MAX_NAME).await?;
                let (name, _) = entry.with_context(|| format!("{key} was listed but is gone"))?;
                Some(name.to_vec())
            }
        };
        let epoch = alarms::clamp(objects[&id].epoch);
        Ok(Row {
            id,
            due_ms: alarms::clamp(alarm.due),
            name,
            epoch,
        })
    });
    let mut rows = each(rows).await?;
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(rows)
}

fn index_snapshot_key() -> String {
    format!("{INDEX}/{}", INDEX_SNAPSHOT.key())
}

/// Writes `rows` as layout 2's index, over one that a run cut short left;
/// [`inspect`] refused any other. Deletes nothing: the store could carry a
/// delete out late and remove a later run's index. Its `leader.json`, without
/// which nothing reads the index, comes last. Returns the snapshot's size too.
async fn write_index(store: &Store<'_>, rows: Vec<Row>) -> Result<(Vec<Row>, u64)> {
    let (rows, snapshot) = blocking(move || {
        let database = alarms::database(&rows)?;
        let snapshot = log::snapshot(INDEX_SNAPSHOT, &database)?;
        Ok((rows, snapshot))
    })
    .await?;
    let size = snapshot.len() as u64;
    store.put(&index_snapshot_key(), snapshot.into()).await?;
    // Only where there is none, so that this write, should the store carry it
    // out late, never undoes what workerd has written since. `check` tells
    // whether the record there is this one.
    let record = Bytes::from_static(INDEX_RECORD);
    store.put_if(INDEX_LEADER, record, PutMode::Create).await?;
    Ok((rows, size))
}

/// Lists the objects again and checks that they are those of `records`, each
/// with the keys and sizes that `expected` gives for its record's size.
async fn check_records<'a>(
    store: &Store<'_>,
    records: impl Iterator<Item = (&'a Id, &'a Bytes)> + Clone,
    expected: impl Fn(u64) -> Listed,
) -> Result<()> {
    let (mut listed, _) = list_objects(store, &mut Budget::of(records.clone())).await?;
    let mut ids = records.map(|(id, record)| (id, expected(record.len() as u64)));
    let changed = ids.find(|(id, expected)| listed.remove(*id).as_ref() != Some(expected));
    let wrong = changed.map(|(id, _)| id).or(listed.keys().next());
    if let Some(id) = wrong {
        Err(anyhow::anyhow!(
            "{} is not as the conversion left it",
            key(id, "")
        ))?;
    }
    Ok(())
}

/// Checks that the bucket holds `objects`, all converted, and `rows` in a
/// snapshot of `size` bytes.
async fn check(
    store: &Store<'_>,
    objects: &BTreeMap<Id, Object>,
    rows: &[Row],
    size: u64,
) -> Result<()> {
    let records = objects.iter().map(|(id, object)| (id, &object.record));
    check_records(store, records, |size| Listed {
        own: Some(RETIRED.len() as u64),
        leader: Some(size),
    })
    .await?;
    let leader = store.get(INDEX_LEADER).await?;
    if leader.is_none_or(|(leader, _)| leader != INDEX_RECORD) {
        Err(anyhow::anyhow!(
            "{INDEX_LEADER} is not as the conversion left it"
        ))?;
    }
    let snapshot = index_snapshot_key();
    let index = store.get_up_to(&snapshot, size).await?;
    let (index, _) = index.context("the new alarm index is gone")?;
    let read = blocking(move || {
        let replay = log::Replay::snapshot(&index)?;
        let at = (INDEX_SNAPSHOT.session, INDEX_SNAPSHOT.frame);
        anyhow::ensure!(replay.next == at, "it is another session's");
        alarms::rows(replay.database()?)
    });
    // Its errors can quote the database, and so the object's body.
    if read.await.ok().is_none_or(|read| read != rows) {
        Err(anyhow::anyhow!(
            "{snapshot} does not read back as the conversion wrote it"
        ))?;
    }
    Ok(())
}

async fn delete_old_alarms_in(store: &Store<'_>, at_once: usize) -> Result<usize> {
    delete_entries(store, at_once, |_| false).await
}

/// Deletes the entries in `alarms/` but those to `keep`, holding at most
/// `at_once` keys, and answers how many.
async fn delete_entries(
    store: &Store<'_>,
    at_once: usize,
    keep: impl Fn(&str) -> bool,
) -> Result<usize> {
    let mut deleted = 0;
    // A key the store lists but does not delete must not keep this going.
    for _ in 0..MAX_PASSES {
        let mut entries = Vec::new();
        store
            .list("alarms", |key, _| {
                if entries.len() < at_once && !keep(key) {
                    entries.push(key.to_string());
                }
            })
            .await?;
        store.delete(&entries).await?;
        deleted += entries.len();
        if entries.len() < at_once {
            return Ok(deleted);
        }
    }
    Err(anyhow::anyhow!("alarms/ still holds entries"))?
}

/// Runs `work`, which SQLite and gzip keep busy, off the async runtime.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    Ok(done.context("the conversion's work stopped")??)
}

/// Runs `tasks`, [`CONCURRENCY`] at a time, and answers with all they did.
/// Once one fails no other starts, but those under way end first: none of
/// their writes may land while the next run is at work.
async fn each<T>(
    mut tasks: impl Iterator<Item = impl Future<Output = Result<T>>>,
) -> Result<Vec<T>> {
    let mut running = FuturesUnordered::new();
    let (mut done, mut error) = (Vec::new(), None);
    loop {
        if error.is_none() {
            running.extend(tasks.by_ref().take(CONCURRENCY - running.len()));
        }
        match (running.next().await, &error) {
            (Some(Ok(ended)), _) => done.push(ended),
            // A refusal says more than a request that failed beside it.
            (Some(Err(_)), Some(Error::Refused(_))) => {}
            (Some(Err(ended)), _) => error = Some(ended),
            (None, _) => break,
        }
    }
    match error {
        Some(error) => Err(error),
        None => Ok(done),
    }
}
