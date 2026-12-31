//! Takes one App's stored data from layout 2 back to layout 1, for an operator
//! who returns to an earlier organismd. See [`super`] for what the layouts
//! differ in.
//!
//! The caller holds the Bucket lease, and no Instance of the App runs. It
//! calls [`inspect`], records in the Registry that the App is converting to
//! layout 1, calls [`convert`], and records layout 1 ([`crate::way_back`]). A run cut short anywhere
//! is finished by a new one that starts with [`inspect`] again.
//!
//! The order keeps every record and alarm in the bucket throughout: the alarm
//! entries are written while the index is whole, each `own.json` while its
//! `leader.json` is there, and the index goes last, its `leader.json` first.
//!
//! While a run is unfinished the Registry's marker, converting to layout 1,
//! keeps every organismd from serving or converting the App. One risk is left:
//! a delete whose answer was lost, that the store carries out only after a
//! later run finished and an organismd converted the App to layout 2 again,
//! would take away the `leader.json` that layout 2 needs, and nothing here can
//! tell. The client sends a delete again only after the store answered with
//! an error, never after no answer, which ends the run with
//! [`super::Error::Retry`]. So a caller whose run ended with [`super::Error::Retry`] lets the
//! Bucket lease run out instead of releasing it.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use object_store::{PutMode, UpdateVersion};
use tokio_util::sync::CancellationToken;

use super::alarms::{self, Id, Row};
use super::log;
use super::store::{MAX_RECORD, Requests, Store};
use super::{
    Budget, INDEX, INDEX_LEADER, LEASE_WAIT, Listed, MAX_KEYS, RETIRED, Record, Result, Wait,
    blocking, delete_entries, each, epoch, foreign_index, key, list_objects, refused,
    wait_for_leases,
};
use crate::bucket::Bucket;

/// What the App's Registry record says, and so what may be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// Layout 2: no way back has begun.
    First,
    /// Layout 2, converting to 1: one was cut short, anywhere.
    Resumed,
    /// Layout 1, converting to 2: a conversion to layout 2 was cut short, and
    /// perhaps its undoing too. No workerd of layout 2 ran.
    Undo,
}

/// What [`inspect`] found, for one [`convert`].
#[derive(Debug)]
pub struct Plan {
    objects: BTreeMap<Id, Object>,
    without_record: usize,
    index: Index,
    requests: Requests,
}

/// An object with a record.
#[derive(Debug)]
struct Object {
    /// The record as stored, which `own.json` gets byte for byte.
    record: Bytes,
    state: State,
}

#[derive(Debug)]
enum State {
    /// `leader.json` holds the record.
    Led(Own),
    /// `own.json` does, and `leader.json` is gone.
    Back,
}

/// The `own.json` beside a `leader.json`.
#[derive(Debug)]
enum Own {
    /// None: the object is newer than layout 2.
    Missing,
    /// Retired, at this version.
    Retired(UpdateVersion),
    /// The record already.
    Record,
}

/// What becomes of the alarms.
#[derive(Debug)]
enum Index {
    /// `alarms/` is still whole: only [`super::delete_old_alarms`] deletes
    /// from it, once the App is in layout 2.
    Kept,
    /// `rows` go to `alarms/`, as read from the index that `leader` names,
    /// `None` for an App that never had one.
    Read {
        leader: Option<Bytes>,
        rows: Vec<Row>,
        left_out: usize,
    },
    /// The run cut short wrote them, and has begun to delete the index.
    Written,
}

/// What a way back did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The objects in layout 1, by this run or one cut short before it.
    pub objects: usize,
    /// Object directories left alone because they hold no record: workerd
    /// treats such an object as absent in either layout.
    pub without_record: usize,
    /// The entries now in `alarms/`.
    pub alarms: usize,
    /// Rows of the index that this run left out, because their object has no
    /// record.
    pub rows_left_out: usize,
    /// The requests made, those of [`inspect`] included.
    pub requests: Requests,
}

/// Checks that App `app`'s stored data can go back to layout 1, and writes
/// nothing. It reads every record, and all of the alarm index.
///
/// Waits up to 40 s for the leases of the App's last Instances to end.
pub async fn inspect(
    bucket: &Bucket,
    app: &str,
    run: Run,
    stop: &CancellationToken,
) -> Result<Plan> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop).to(1);
    inspect_in(&store, run, &LEASE_WAIT).await
}

/// Takes App `app`'s stored data back to layout 1 as `plan` found it, once
/// the Registry says that this began.
pub async fn convert(
    bucket: &Bucket,
    app: &str,
    plan: Plan,
    stop: &CancellationToken,
) -> Result<Report> {
    let store = Store::new(bucket.store(), app, bucket.fence(), stop).to(1);
    convert_in(&store, plan).await
}

pub(super) async fn inspect_in(store: &Store<'_>, run: Run, wait: &Wait) -> Result<Plan> {
    wait_for_leases(store, wait).await?;
    // More than a conversion to layout 2 may keep, so that an App that has
    // grown since can still go back: this is one App at a time.
    let mut budget = Budget {
        limit: log::LIMIT,
        used: 0,
    };
    let (listed, without_record) = list_objects(store, &mut budget).await?;
    budget.check(store)?;
    let objects = listed.into_iter();
    let objects = each(objects.map(|(id, listed)| read_object(store, run, id, listed))).await?;
    let objects = objects.into_iter().collect();
    let index = read_index(store, run, &objects).await?;
    Ok(Plan {
        objects,
        without_record,
        index,
        requests: store.requests(),
    })
}

/// Reads the records of the object `id`, listed as `listed`, and refuses any
/// that neither layout 2 nor the cut `run` leaves. `leader.json` is the truth
/// as long as it is there.
async fn read_object(store: &Store<'_>, run: Run, id: Id, listed: Listed) -> Result<(Id, Object)> {
    let (own_key, leader_key) = (key(&id, "own.json"), key(&id, "leader.json"));
    let read = async |key: &str, listed: Option<u64>| -> Result<Option<(Bytes, UpdateVersion)>> {
        let Some(size) = listed else {
            return Ok(None);
        };
        let found = store.get_listed(key, size, MAX_RECORD).await?;
        Ok(Some(found.ok_or_else(|| gone(key))?))
    };
    let leader = read(&leader_key, listed.leader).await?;
    let own = read(&own_key, listed.own).await?;
    let Some((record, _)) = leader else {
        // Listed with one record at least.
        let (record, _) = own.ok_or_else(|| gone(&own_key))?;
        if record == RETIRED {
            return refused(
                store,
                format!("{own_key} is converted but {leader_key} is missing"),
            );
        }
        if epoch(&record).is_none() {
            return refused(store, format!("{own_key} is no owner record"));
        }
        // workerd of layout 2 would start this object empty.
        if run == Run::First {
            return refused(
                store,
                format!("{own_key} has no leader.json beside it: an older workerd ran on it"),
            );
        }
        let state = State::Back;
        return Ok((id, Object { record, state }));
    };
    if epoch(&record).is_none() {
        return refused(store, format!("{leader_key} is no leader record"));
    }
    let own = match own {
        // A conversion to layout 2 always leaves an own.json.
        None if run == Run::Undo => {
            return refused(store, format!("{leader_key} has no own.json beside it"));
        }
        None => Own::Missing,
        Some((own, version)) if own == RETIRED => Own::Retired(version),
        Some((own, _)) if own == record => Own::Record,
        Some(_) => return refused(store, format!("{own_key} differs from {leader_key}")),
    };
    let state = State::Led(own);
    Ok((id, Object { record, state }))
}

fn gone(key: &str) -> anyhow::Error {
    anyhow::anyhow!("{key} was listed but is gone")
}

/// Reads the alarm index whole, unless the cut `run` is past it.
///
/// A row whose object has no record is left out. workerd creates an object's
/// `leader.json` before the object can set an alarm (`Leaders::open_fresh`) and
/// never deletes it, so such an object holds nothing, no alarm either: waking
/// it would start it empty, find no alarm, and clear the row.
async fn read_index(store: &Store<'_>, run: Run, objects: &BTreeMap<Id, Object>) -> Result<Index> {
    let mut files = Vec::new();
    store
        .list(INDEX, |key, size| {
            if files.len() <= MAX_KEYS {
                files.push((key.to_string(), size));
            }
        })
        .await?;
    if files.len() > MAX_KEYS {
        return refused(store, format!("{INDEX}/ holds more than {MAX_KEYS} files"));
    }
    if run == Run::Undo {
        let keys = files.into_iter().map(|(key, _)| key).collect();
        return match foreign_index(store, keys).await? {
            None => Ok(Index::Kept),
            Some(key) => refused(store, format!("{key} shows that a newer workerd ran on it")),
        };
    }
    let Some((leader, _)) = store.get(INDEX_LEADER).await? else {
        return match (run, files.first()) {
            // [`delete_index`] deletes it first.
            (Run::Resumed, _) => Ok(Index::Written),
            (_, None) => Ok(Index::Read {
                leader: None,
                rows: Vec::new(),
                left_out: 0,
            }),
            (_, Some((key, _))) => {
                refused(store, format!("{key} is there but {INDEX_LEADER} is not"))
            }
        };
    };
    let mut rows = match serde_json::from_slice::<Record>(&leader) {
        Ok(record) if record.from <= record.epoch => match u32::try_from(record.from) {
            Ok(session) => replay_index(store, session, &files, log::LIMIT).await?,
            Err(_) => return refused(store, format!("{INDEX_LEADER} names no session")),
        },
        _ => return refused(store, format!("{INDEX_LEADER} is no leader record")),
    };
    let all = rows.len();
    rows.retain(|row| objects.contains_key(&row.id));
    Ok(Index::Read {
        leader: Some(leader),
        left_out: all - rows.len(),
        rows,
    })
}

/// The rows of the index as a new leader would recover them from `session`,
/// the `from` of its `leader.json`; `listed` are all keys below the index and
/// their sizes, of which at most `limit` bytes are read.
/// `Leaders::take_over_held` recovers nothing from session 0, and reads the
/// bucket alone, never a dead Instance's disk.
pub(super) async fn replay_index(
    store: &Store<'_>,
    session: u32,
    listed: &[(String, u64)],
    limit: u64,
) -> Result<Vec<Row>> {
    if session == 0 {
        return Ok(Vec::new());
    }
    let files = listed.iter().filter_map(|(key, size)| {
        let file = log::File::parse(key.strip_prefix(INDEX)?.strip_prefix('/')?)?;
        (file.session == session).then_some((file, *size))
    });
    let sizes: HashMap<log::File, u64> = files.collect();
    let plan = log::plan(&sizes.keys().copied().collect::<Vec<_>>());
    let total: u64 = plan.iter().map(|file| sizes[file]).sum();
    if total > limit {
        return refused(
            store,
            format!("the alarm index can't be read: its files have {total} bytes, over the limit"),
        );
    }
    let mut files = each(plan.into_iter().map(|file| {
        let size = sizes[&file];
        async move {
            let key = format!("{INDEX}/{}", file.key());
            let read = store.get_up_to(&key, size).await?;
            let (body, _) = read.ok_or_else(|| gone(&key))?;
            Ok((file, body))
        }
    }))
    .await?;
    // [`each`] answers in the order they ended; a snapshot goes first, also
    // before a batch up to the same frame.
    files.sort_by_key(|(file, _)| (!file.snapshot, file.frame));
    let read = blocking(move || {
        let replay = match log::replay(session, &files) {
            Ok(replay) => replay,
            Err(error) => return Ok(Err(error)),
        };
        let lanes: Vec<_> = replay.lanes.iter().flatten().collect();
        let rows = match lanes[..] {
            // Nothing was committed.
            [] => Ok(Vec::new()),
            [lane] if lane.name == log::DB => alarms::sound_rows(&lane.database),
            _ => Err(anyhow::anyhow!("it holds other databases than the index")),
        };
        match rows {
            // This machine's disk, not the index.
            Err(error) if alarms::is_local(&error) => Err(error),
            rows => Ok(rows),
        }
    });
    match read.await? {
        Ok(rows) => Ok(rows),
        Err(error) => refused(store, format!("the alarm index can't be read: {error:#}")),
    }
}

pub(super) async fn convert_in(store: &Store<'_>, plan: Plan) -> Result<Report> {
    store.count(plan.requests);
    let mut rows_left_out = 0;
    match plan.index {
        Index::Kept => {}
        Index::Read {
            leader,
            rows,
            left_out,
        } => {
            let now = store.get(INDEX_LEADER).await?.map(|(now, _)| now);
            if now.is_none() && leader.is_some() {
                // A cut run's delete landed late: the entries are written.
                Err(gone(INDEX_LEADER))?;
            }
            if now != leader {
                return refused(
                    store,
                    format!("{INDEX_LEADER} changed during the conversion"),
                );
            }
            write_entries(store, rows).await?;
            rows_left_out = left_out;
        }
        Index::Written => delete_stale_entries(store).await?,
    }
    let objects = &plan.objects;
    let tasks = objects.iter();
    each(tasks.map(|(id, object): (&Id, &Object)| restore_object(store, id, object))).await?;
    delete_index(store).await?;
    let alarms = check(store, objects).await?;
    Ok(Report {
        objects: objects.len(),
        without_record: plan.without_record,
        alarms,
        rows_left_out,
        requests: store.requests(),
    })
}

/// Leaves in `alarms/` one entry for each of `rows` and nothing else.
///
/// The keys are the same in every run, as the index is until they are all
/// written, and none of them is ever deleted: the store could carry a cut
/// run's delete out late, after a later run wrote the entry again.
async fn write_entries(store: &Store<'_>, rows: Vec<Row>) -> Result<()> {
    let entries: BTreeMap<String, Bytes> = (rows.into_iter().zip(1..))
        .map(|(row, seq)| {
            let key = alarms::entry(&row, seq);
            (key, row.name.unwrap_or_default().into())
        })
        .collect();
    delete_entries(store, MAX_KEYS, |key| entries.contains_key(key)).await?;
    let tasks = entries.iter();
    each(tasks.map(|(key, name): (&String, &Bytes)| store.put(key, name.clone()))).await?;
    // While the index is still there to write them from again.
    let (mut written, mut others) = (0, 0);
    store
        .list("alarms", |key, size| {
            match entries
                .get(key)
                .is_some_and(|name| name.len() as u64 == size)
            {
                true => written += 1,
                false => others += 1,
            }
        })
        .await?;
    if (written, others) != (entries.len(), 0) {
        Err(anyhow::anyhow!(
            "the entries in alarms/ are not as the conversion wrote them"
        ))?;
    }
    Ok(())
}

/// Deletes the entries in `alarms/` that no way back wrote. There are none
/// after [`write_entries`]; a run on an App without an index that was cut
/// while it deleted stale ones looks the same to the next, though.
async fn delete_stale_entries(store: &Store<'_>) -> Result<()> {
    let ours = format!("alarms/{}/", alarms::NODE);
    delete_entries(store, MAX_KEYS, |key| key.starts_with(&ours)).await?;
    Ok(())
}

/// Gives the object `id` its `own.json`, and only once the store answers with
/// it deletes its `leader.json`, so that at any time one of them holds the
/// record.
async fn restore_object(store: &Store<'_>, id: &Id, object: &Object) -> Result<()> {
    let State::Led(own) = &object.state else {
        return Ok(());
    };
    let (own_key, leader_key) = (key(id, "own.json"), key(id, "leader.json"));
    let record = &object.record;
    // None when a cut run's delete landed late: own.json was there before it.
    let leader = store.get(&leader_key).await?;
    if leader.is_some_and(|(leader, _)| leader != record) {
        return refused(store, format!("{leader_key} changed during the conversion"));
    }
    let mode = match own {
        Own::Missing => Some(PutMode::Create),
        Own::Retired(version) => Some(PutMode::Update(version.clone())),
        Own::Record => None,
    };
    if let Some(mode) = mode {
        store.put_if(&own_key, record.clone(), mode).await?;
    }
    match store.get(&own_key).await? {
        Some((own, _)) if own == record => {}
        Some((own, _)) if own != RETIRED => {
            return refused(store, format!("{own_key} changed during the conversion"));
        }
        _ => Err(anyhow::anyhow!("{own_key} does not hold what was written"))?,
    }
    store.delete(&[leader_key]).await
}

/// Deletes layout 2's alarm index. Its `leader.json` goes first, and has to
/// be gone before the rest: with it and without its log the index would read
/// as an empty one.
async fn delete_index(store: &Store<'_>) -> Result<()> {
    let mut keys = Vec::new();
    (store.list(INDEX, |key, _| keys.push(key.to_string()))).await?;
    let (leader, rest): (Vec<_>, Vec<_>) = keys.into_iter().partition(|key| key == INDEX_LEADER);
    if !leader.is_empty() {
        store.delete(&leader).await?;
        if store.get(INDEX_LEADER).await?.is_some() {
            Err(anyhow::anyhow!("{INDEX_LEADER} is still there"))?;
        }
    }
    store.delete(&rest).await
}

/// Checks that the bucket holds `objects`, all in layout 1, and nothing of
/// layout 2, and answers how many entries `alarms/` has.
async fn check(store: &Store<'_>, objects: &BTreeMap<Id, Object>) -> Result<usize> {
    let records = objects.iter().map(|(id, object)| (id, &object.record));
    let (mut listed, _) = list_objects(store, &mut Budget::of(records)).await?;
    let changed = objects.iter().find(|(id, object)| {
        let back = Listed {
            own: Some(object.record.len() as u64),
            leader: None,
        };
        listed.remove(*id) != Some(back)
    });
    let wrong = changed.map(|(id, _)| id).or(listed.keys().next());
    if let Some(id) = wrong {
        Err(anyhow::anyhow!(
            "{} is not as the conversion left it",
            key(id, "")
        ))?;
    }
    let mut left = None;
    (store.list(INDEX, |key, _| left = Some(key.to_string()))).await?;
    if let Some(key) = left {
        Err(anyhow::anyhow!("{key} is still there"))?;
    }
    let mut entries = 0;
    store.list("alarms", |_, _| entries += 1).await?;
    Ok(entries)
}
