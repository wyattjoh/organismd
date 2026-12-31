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
    /// the same.
    Refused(String),
    /// Another run may succeed.
    Retry(anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::Retry(error) => write!(f, "{error:#}"),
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
    #[serde(rename = "from")]
    _from: u64,
}

/// The part of an Instance's `nodes/<node>.json` that says how long it lives.
#[derive(Deserialize)]
struct Node {
    node: String,
    expires_ms: u64,
}

/// The sizes of an object's two records, as listed.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listed {
    own: Option<u64>,
    leader: Option<u64>,
}

fn refused<T>(app: &Store<'_>, why: impl fmt::Display) -> Result<T> {
    Err(Error::Refused(format!(
        "App {}'s stored data can't be converted to layout 2: {why}",
        app.app()
    )))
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
    inspect_in(&store, marked, &LEASE_WAIT).await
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
    delete_old_alarms_in(&store).await
}

async fn inspect_in(store: &Store<'_>, marked: bool, wait: &Wait) -> Result<Plan> {
    wait_for_leases(store, wait).await?;
    let listed = list_objects(store).await?;
    let mut index = Vec::new();
    (store.list(INDEX, |key, _| index.push(key.to_string()))).await?;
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
    // Read every record and alarm before the first write, so that one that is refused
    // leaves the App as it was.
    let without_record = listed.values().filter(|listed| listed.is_empty()).count();
    let recorded = listed.into_iter().filter(|(_, listed)| !listed.is_empty());
    let objects = each(recorded.map(|(id, listed)| read_object(store, id, listed))).await?;
    let objects = objects.into_iter().collect();
    let (alarms, entries_left_out) = read_old_alarms(store, &objects).await?;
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
    while let Some(node) = live_node(store).await? {
        if tokio::time::Instant::now() >= deadline {
            Err(anyhow::anyhow!(
                "workerd instance {node} still holds a lease on App {}'s stored data",
                store.app()
            ))?;
        }
        store.sleep(wait.interval).await?;
    }
    Ok(())
}

/// An Instance whose lease is still valid.
async fn live_node(store: &Store<'_>) -> Result<Option<String>> {
    let mut keys = Vec::new();
    store
        .list("nodes", |key, _| {
            if key.ends_with(".json") {
                keys.push(key.to_string());
            }
        })
        .await?;
    for key in keys {
        // One deleted since the listing holds no lease.
        let Some((body, _)) = store.get(&key).await? else {
            continue;
        };
        let Ok(node) = serde_json::from_slice::<Node>(&body) else {
            return refused(store, format!("{key} is no lease, so one may be valid"));
        };
        if node.expires_ms.saturating_add(CLOCK_SKEW_MS) > lease::now_ms() {
            return Ok(Some(node.node));
        }
    }
    Ok(None)
}

fn key((namespace, actor): &Id, name: &str) -> String {
    format!("do/{namespace}/{actor}/{name}")
}

/// Every object that has anything stored.
async fn list_objects(store: &Store<'_>) -> Result<BTreeMap<Id, Listed>> {
    let mut objects = BTreeMap::<Id, Listed>::new();
    store
        .list("do", |key, size| {
            let mut parts = key.splitn(4, '/').skip(1);
            let (Some(namespace), Some(actor), Some(name)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let id = (namespace.to_string(), actor.to_string());
            let listed = objects.entry(id).or_default();
            match name {
                "own.json" => listed.own = Some(size),
                "leader.json" => listed.leader = Some(size),
                _ => {}
            }
        })
        .await?;
    Ok(objects)
}

impl Listed {
    /// Whether neither record is there.
    fn is_empty(&self) -> bool {
        *self == Self::default()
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
    if listed.own.is_none() {
        return refused(store, format!("{leader_key} has no own.json beside it"));
    }
    let gone = |key: &str| anyhow::anyhow!("{key} was listed but is gone");
    let (body, own) = (store.get(&own_key).await?).ok_or_else(|| gone(&own_key))?;
    let leader = match listed.leader {
        None => None,
        Some(_) => Some((store.get(&leader_key).await?).ok_or_else(|| gone(&leader_key))?),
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

/// The alarms of `objects` in layout 1's index, each at the earliest time
/// any of its entries has, and how many entries were left out.
async fn read_old_alarms(
    store: &Store<'_>,
    objects: &BTreeMap<Id, Object>,
) -> Result<(Vec<Row>, usize)> {
    struct Alarm {
        due: u64,
        /// The earliest entry that carries the object's name in its body.
        named: Option<(u64, String)>,
    }
    let mut alarms = BTreeMap::<Id, Alarm>::new();
    let mut left_out = 0;
    store
        .list("alarms", |key, size| {
            let entry = alarms::parse_entry(key).filter(|(id, _)| objects.contains_key(id));
            let Some((id, due)) = entry else {
                left_out += 1;
                return;
            };
            let named = (size > 0).then(|| (due, key.to_string()));
            let alarm = alarms.entry(id).or_insert(Alarm { due, named: None });
            alarm.due = alarm.due.min(due);
            alarm.named = alarm.named.take().into_iter().chain(named).min();
        })
        .await?;
    let rows = alarms.into_iter().map(|(id, alarm)| async move {
        let name = match &alarm.named {
            None => None,
            Some((_, key)) => {
                let entry = store.get(key).await?;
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
    Ok((rows, left_out))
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

/// Checks that the bucket holds `objects`, all converted, and `rows` in a
/// snapshot of `size` bytes.
async fn check(
    store: &Store<'_>,
    objects: &BTreeMap<Id, Object>,
    rows: &[Row],
    size: u64,
) -> Result<()> {
    let mut listed = list_objects(store).await?;
    listed.retain(|_, listed| !listed.is_empty());
    let changed = objects.iter().find(|(id, object)| {
        let converted = Listed {
            own: Some(RETIRED.len() as u64),
            leader: Some(object.record.len() as u64),
        };
        listed.remove(*id) != Some(converted)
    });
    let wrong = changed.map(|(id, _)| id).or(listed.keys().next());
    if let Some(id) = wrong {
        Err(anyhow::anyhow!(
            "{} is not as the conversion left it",
            key(id, "")
        ))?;
    }
    let leader = store.get(INDEX_LEADER).await?;
    if leader.is_none_or(|(leader, _)| leader != INDEX_RECORD) {
        Err(anyhow::anyhow!(
            "{INDEX_LEADER} is not as the conversion left it"
        ))?;
    }
    let index = store.get_up_to(&index_snapshot_key(), size).await?;
    let (index, _) = index.context("the new alarm index is gone")?;
    let read = blocking(move || {
        let replay = log::Replay::snapshot(&index)?;
        let at = (INDEX_SNAPSHOT.session, INDEX_SNAPSHOT.frame);
        anyhow::ensure!(replay.next == at, "it is another session's");
        alarms::rows(replay.database()?)
    });
    if read.await.context("read the new alarm index back")? != rows {
        Err(anyhow::anyhow!("the new alarm index reads back otherwise"))?;
    }
    Ok(())
}

async fn delete_old_alarms_in(store: &Store<'_>) -> Result<usize> {
    let mut entries = Vec::new();
    (store.list("alarms", |key, _| entries.push(key.to_string()))).await?;
    store.delete(&entries).await?;
    Ok(entries.len())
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
