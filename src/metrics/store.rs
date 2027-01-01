//! What was counted and sampled: a cell per App, Worker, Version and minute,
//! and each Instance's CPU and memory per minute, for the last 24 hours, within
//! [`LIMIT`] bytes for every App together. It also notes which hours changed,
//! for [`super::saver`] to store.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use super::errors::{Errors, HTTP_5XX, OTHER};
use super::histogram::{BUCKET_BYTES, Histogram};
use super::ring::{Slice, Slices};
use super::{HOUR_MS, Invocation, Source};
use crate::lease::now_ms;

/// The memory every App's metrics may take together, by the estimate below.
const LIMIT: usize = 64 * 1024 * 1024;

/// How many minutes back a cell is kept.
const RETAINED_MINUTES: u64 = 24 * 60;

/// How many Versions of an App are counted apart in one hour; the rest are
/// counted together as [`OTHER`].
const VERSIONS_PER_HOUR: usize = 8;

/// How many Instances of an App are kept in one hour; a further one isn't, as
/// folding two together would give a figure neither had.
const INSTANCES_PER_HOUR: usize = 16;

/// How many Worker and Version names an App's cells can tell apart at once,
/// as many as an id can name.
const MAX_NAMES: usize = 1 << 16;

/// The most one hold of the lock copies out for a read: an hour of minutes,
/// or fewer once they have this many cells.
const PIECE_MINUTES: usize = 60;
const PIECE_CELLS: usize = 2048;
/// The most invocations one hold of the lock counts.
const PIECE_INVOCATIONS: usize = 1000;

/// The longest duration and the oldest end an invocation is taken at.
const MAX_DURATION_US: u64 = 24 * 60 * 60 * 1_000_000;
const MAX_AGE_MS: u64 = 5 * 60 * 1000;
const MAX_AHEAD_MS: u64 = 5 * 1000;
/// How long workerd's warning of dropped spans stands for: it says so at most
/// once an hour.
const EXPORTER_MINUTES: u64 = 60;

/// The most cells one answer over stored hours holds.
pub const MAX_ANSWER_CELLS: usize = 200_000;

/// Whether nothing more is counted in `hour` at `now`: no invocation is put
/// in a minute more than [`MAX_AGE_MS`] old.
pub fn complete(hour: u64, now: u64) -> bool {
    now >= (hour + 1) * HOUR_MS + MAX_AGE_MS
}

/// How long a deleted App is remembered, so a batch its Instance sent before
/// it was reaped, and decoded late, doesn't count it again.
const DELETED_MINUTES: u64 = 60;

/// The estimate's entry sizes: what each takes beside its own bytes, in map
/// nodes and allocations.
const APP_BYTES: usize = 256;
const MINUTE_BYTES: usize = 128;
const NAME_BYTES: usize = 128;
const HOUR_VERSION_BYTES: usize = 32;
const CELL_OVERHEAD_BYTES: usize = 16;
const CELL_BYTES: usize = size_of::<Cell>() + CELL_OVERHEAD_BYTES;
const INSTANCE_HOUR_BYTES: usize = 128;
/// Beside its entries, which [`Errors::bytes`] estimates.
const HOUR_ERRORS_BYTES: usize = 128;
const SAMPLE_BYTES: usize = size_of::<(u64, Usage)>();

fn name_bytes(name: &str) -> usize {
    name.len() + NAME_BYTES
}

/// What one cell counted. Each count stops at `u32::MAX` rather than wrap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counts {
    pub count: u32,
    pub errors: u32,
    /// Indexed by [`Trigger`].
    pub triggers: [u32; 5],
    /// 1xx to 5xx, then the invocations that answered no status.
    pub statuses: [u32; 6],
    /// In microseconds.
    pub duration: Histogram,
}

impl Counts {
    fn add(&mut self, invocation: &Invocation) {
        let status = invocation.status;
        let class = match status {
            Some(status @ 100..=599) => usize::from(status / 100) - 1,
            _ => 5,
        };
        let failed = failed(invocation);
        self.count = self.count.saturating_add(1);
        self.errors = self.errors.saturating_add(u32::from(failed));
        let trigger = &mut self.triggers[invocation.trigger.index()];
        *trigger = trigger.saturating_add(1);
        self.statuses[class] = self.statuses[class].saturating_add(1);
        self.duration.record(duration(invocation));
    }

    /// Adds another cell's figures, as of the same period stored or of a
    /// minute within an hour.
    pub fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.errors = self.errors.saturating_add(other.errors);
        for (mine, theirs) in self.triggers.iter_mut().zip(other.triggers) {
            *mine = mine.saturating_add(theirs);
        }
        for (mine, theirs) in self.statuses.iter_mut().zip(other.statuses) {
            *mine = mine.saturating_add(theirs);
        }
        self.duration.merge(&other.duration);
    }
}

/// Whether `invocation` is an error: it did not end `ok`, or answered a 5xx.
fn failed(invocation: &Invocation) -> bool {
    !invocation.ok || matches!(invocation.status, Some(500..=599))
}

fn duration(invocation: &Invocation) -> u64 {
    invocation.duration_us.min(MAX_DURATION_US)
}

/// An Instance's cgroup samples of one minute. Sums and their number, so
/// minutes merge into hours exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub samples: u32,
    /// CPU is in thousandths of a percent of one core.
    pub cpu_sum: u64,
    pub cpu_max: u32,
    /// Memory is in bytes.
    pub memory_sum: u64,
    pub memory_max: u64,
}

impl Usage {
    pub fn merge(&mut self, other: &Self) {
        self.samples = self.samples.saturating_add(other.samples);
        self.cpu_sum = self.cpu_sum.saturating_add(other.cpu_sum);
        self.cpu_max = self.cpu_max.max(other.cpu_max);
        self.memory_sum = self.memory_sum.saturating_add(other.memory_sum);
        self.memory_max = self.memory_max.max(other.memory_max);
    }
}

/// An hour since the Unix epoch and an Instance sampled in it: its generation,
/// its Version's id in the App's [`Names`] and its Ceiling in MB. One that
/// differs in any of them is another.
type InstanceHour = (u64, u64, u16, u32);

/// Every [`InstanceHour`] of the hours in `hours`.
fn hours(hours: std::ops::Range<u64>) -> std::ops::Range<InstanceHour> {
    (hours.start, 0, 0, 0)..(hours.end, 0, 0, 0)
}

/// A Worker's and a Version's figures for one minute, naming both by their ids
/// in the App's [`Names`].
struct Cell {
    worker: u16,
    version: u16,
    counts: Counts,
}

#[derive(Default)]
struct Minute {
    /// Sorted by Worker id, then Version id.
    cells: Vec<Cell>,
    /// Batches not counted, in whole or in part.
    dropped: u32,
    /// workerd dropped spans before they were sent.
    exporter: bool,
}

impl Minute {
    fn find(&self, worker: u16, version: u16) -> Result<usize, usize> {
        self.cells
            .binary_search_by_key(&(worker, version), |cell| (cell.worker, cell.version))
    }

    fn drop_batch(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    fn bytes(&self) -> usize {
        let cells =
            (self.cells.iter()).map(|cell| CELL_BYTES + cell.counts.duration.len() * BUCKET_BYTES);
        MINUTE_BYTES + cells.sum::<usize>()
    }
}

/// The Worker and Version names an App's cells and hours refer to by id, each
/// held once and forgotten when nothing refers to it any more.
#[derive(Default)]
struct Names {
    /// By id, the name and how many refer to it. Maps, so a name forgotten
    /// leaves no memory behind.
    names: BTreeMap<u16, (Arc<str>, u32)>,
    ids: BTreeMap<Arc<str>, u16>,
    /// Where the search for a free id starts.
    next: u16,
}

impl Names {
    fn len(&self) -> usize {
        self.ids.len()
    }

    fn id(&self, name: &str) -> Option<u16> {
        self.ids.get(name).copied()
    }

    fn name(&self, id: u16) -> &Arc<str> {
        &self.names[&id].0
    }

    /// The id of `name`, given one if need be: the caller has checked that
    /// fewer than [`MAX_NAMES`] are taken, and [`Names::hold`]s it.
    fn intern(&mut self, name: &str) -> u16 {
        if let Some(id) = self.id(name) {
            return id;
        }
        while self.names.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let id = self.next;
        self.next = id.wrapping_add(1);
        let name = Arc::<str>::from(name);
        self.names.insert(id, (name.clone(), 0));
        self.ids.insert(name, id);
        id
    }

    fn hold(&mut self, id: u16) {
        if let Some((_, uses)) = self.names.get_mut(&id) {
            *uses += 1;
        }
    }

    /// Gives up one reference to `id`, and returns the bytes that freed.
    fn release(&mut self, id: u16) -> usize {
        if let Some((_, uses)) = self.names.get_mut(&id) {
            *uses -= 1;
            if *uses > 0 {
                return 0;
            }
        }
        let Some((name, _)) = self.names.remove(&id) else {
            return 0;
        };
        self.ids.remove(&name);
        name_bytes(&name)
    }

    fn bytes(&self) -> usize {
        self.ids.keys().map(|name| name_bytes(name)).sum()
    }
}

/// One incarnation of an App.
struct App {
    created: u64,
    /// By minute since the Unix epoch.
    minutes: BTreeMap<u64, Minute>,
    /// By hour since the Unix epoch, the ids of the Versions counted apart in
    /// it.
    versions: BTreeMap<u64, Vec<u16>>,
    /// Each Instance's minutes of an hour, in order and with no spare
    /// capacity.
    instances: BTreeMap<InstanceHour, Vec<(u64, Usage)>>,
    /// By hour, what its errors were.
    errors: BTreeMap<u64, Errors>,
    names: Names,
    /// The hours that changed since they were last copied to be stored.
    unsaved: BTreeSet<u64>,
    /// The hours not yet copied to be rolled into their day.
    unfolded: BTreeSet<u64>,
    /// The hours loaded only in part, which must not replace what is stored.
    partial: BTreeSet<u64>,
    /// The last minute workerd said it dropped spans in. It says so at most
    /// once an hour, so that stands for the hour after it too.
    exporter_at: Option<u64>,
}

impl App {
    fn bytes(&self, name: &str) -> usize {
        APP_BYTES
            + name.len()
            + self.minutes.values().map(Minute::bytes).sum::<usize>()
            + self.versions.values().map(Vec::len).sum::<usize>() * HOUR_VERSION_BYTES
            + self.instances.len() * INSTANCE_HOUR_BYTES
            + self.instances.values().map(Vec::len).sum::<usize>() * SAMPLE_BYTES
            + self.names.bytes()
            + (self.errors.values())
                .map(|errors| HOUR_ERRORS_BYTES + errors.bytes())
                .sum::<usize>()
    }

    /// Removes the minutes before `oldest`, the hours wholly before it and the
    /// names only they referred to. An hour that has lost a minute is stored
    /// no more.
    fn expire(&mut self, oldest: u64, bytes: &mut usize) {
        let whole = oldest.div_ceil(60);
        for hours in [&mut self.unsaved, &mut self.unfolded, &mut self.partial] {
            while hours.first().is_some_and(|&hour| hour < whole) {
                hours.pop_first();
            }
        }
        while let Some(minute) = self.minutes.first_entry()
            && *minute.key() < oldest
        {
            let minute = minute.remove();
            *bytes -= minute.bytes();
            for cell in &minute.cells {
                *bytes -= self.names.release(cell.worker);
                *bytes -= self.names.release(cell.version);
            }
        }
        while let Some(hour) = self.versions.first_entry()
            && (*hour.key() + 1) * 60 <= oldest
        {
            for version in hour.remove() {
                *bytes -= HOUR_VERSION_BYTES + self.names.release(version);
            }
        }
        while let Some(hour) = self.errors.first_entry()
            && (*hour.key() + 1) * 60 <= oldest
        {
            *bytes -= HOUR_ERRORS_BYTES + hour.remove().bytes();
        }
        let names = &mut self.names;
        self.instances.retain(|&(hour, _, version, _), samples| {
            if hour * 60 >= oldest {
                return true;
            }
            let old = samples.partition_point(|&(at, _)| at < oldest);
            if old > 0 {
                samples.drain(..old);
                samples.shrink_to_fit();
                *bytes -= old * SAMPLE_BYTES;
            }
            if samples.is_empty() {
                *bytes -= INSTANCE_HOUR_BYTES + names.release(version);
            }
            !samples.is_empty()
        });
    }

    fn is_empty(&self, oldest: u64) -> bool {
        // An hour loaded in part must go on being known as one, and a warning
        // of workerd's covers the hour after it.
        self.minutes.is_empty()
            && self.instances.is_empty()
            && self.partial.is_empty()
            && (self.exporter_at).is_none_or(|at| at + EXPORTER_MINUTES < oldest)
    }

    /// Folds `usage` into the Instance's minute `at`, unless it would take
    /// memory past `limit`, names past `max_names` or the hour past its
    /// Instances; false when memory or names had no room for it. One past the
    /// hour's Instances is not kept either way, which is no such lack.
    fn sample(
        &mut self,
        at: u64,
        (generation, version, ceiling_mb): (u64, &str, u32),
        usage: &Usage,
        bytes: &mut usize,
        (limit, max_names): (usize, usize),
    ) -> bool {
        let hour = at / 60;
        let id = self.names.id(version);
        let key = id.map(|id| (hour, generation, id, ceiling_mb));
        let samples = key.and_then(|key| self.instances.get(&key));
        let new_instance = samples.is_none();
        let found = samples.map(|samples| samples.binary_search_by_key(&at, |&(at, _)| at));
        let mut cost = SAMPLE_BYTES;
        if matches!(found, Some(Ok(_))) {
            cost = 0;
        }
        if new_instance {
            let kept = self.instances.range(hours(hour..hour + 1));
            if kept.count() >= INSTANCES_PER_HOUR {
                return true;
            }
            cost += INSTANCE_HOUR_BYTES;
        }
        if id.is_none() {
            if self.names.len() >= max_names {
                return false;
            }
            cost += name_bytes(version);
        }
        if cost > 0 && *bytes + cost > limit {
            return false;
        }
        *bytes += cost;

        let version = self.names.intern(version);
        if new_instance {
            self.names.hold(version);
        }
        let key = (hour, generation, version, ceiling_mb);
        let samples = self.instances.entry(key).or_default();
        match samples.binary_search_by_key(&at, |&(at, _)| at) {
            Ok(index) => samples[index].1.merge(usage),
            Err(index) => {
                samples.reserve_exact(1);
                samples.insert(index, (at, *usage));
            }
        }
        true
    }

    /// The minute `at`, made if need be, whatever the limit: there are at
    /// most [`RETAINED_MINUTES`] for each App.
    fn minute(&mut self, at: u64, bytes: &mut usize) -> &mut Minute {
        self.changed(at);
        self.minutes.entry(at).or_insert_with(|| {
            *bytes += MINUTE_BYTES;
            Minute::default()
        })
    }

    /// Lets `add` change the errors of `hour`, with the memory `limit` leaves
    /// them. The hour's entry is made whatever the limit: there are at most
    /// as many as it has minutes.
    fn errors(
        &mut self,
        hour: u64,
        bytes: &mut usize,
        limit: usize,
        add: impl FnOnce(&mut Errors, &mut usize) -> bool,
    ) -> bool {
        let errors = self.errors.entry(hour).or_insert_with(|| {
            *bytes += HOUR_ERRORS_BYTES;
            Errors::default()
        });
        let left = limit.saturating_sub(*bytes);
        let mut room = left;
        let whole = add(errors, &mut room);
        *bytes += left - room;
        whole
    }

    fn changed(&mut self, minute: u64) {
        self.unsaved.insert(minute / 60);
        self.unfolded.insert(minute / 60);
    }

    /// The cell of `worker` in minute `at`, made if need be, unless that and
    /// the buckets `grows` says its histogram gains would take memory past
    /// `limit` or names past `max_names`.
    fn cell(
        &mut self,
        at: u64,
        worker: &str,
        version: &str,
        grows: impl FnOnce(&Histogram) -> usize,
        bytes: &mut usize,
        (limit, max_names): (usize, usize),
    ) -> Option<&mut Counts> {
        let hour = at / 60;
        let apart = self.versions.get(&hour).map_or(&[][..], Vec::as_slice);
        let known = (self.names.id(version)).is_some_and(|id| apart.contains(&id));
        let full = apart.len() >= VERSIONS_PER_HOUR;
        let version = if known || !full { version } else { OTHER };
        let new_version = !known && !full;

        let (worker_id, version_id) = (self.names.id(worker), self.names.id(version));
        let minute = self.minutes.get(&at);
        let found = minute.and_then(|minute| {
            let index = minute.find(worker_id?, version_id?).ok()?;
            Some(&minute.cells[index].counts.duration)
        });
        let new_buckets = grows(found.unwrap_or(&Histogram::default()));
        let mut cost = new_buckets * BUCKET_BYTES;
        if minute.is_none() {
            cost += MINUTE_BYTES;
        }
        if found.is_none() {
            cost += CELL_BYTES;
        }
        if new_version {
            cost += HOUR_VERSION_BYTES;
        }
        let mut new_names = 0;
        if worker_id.is_none() {
            cost += name_bytes(worker);
            new_names += 1;
        }
        if version_id.is_none() && (worker_id.is_some() || version != worker) {
            cost += name_bytes(version);
            new_names += 1;
        }
        // Without an id to give a name, its cell can't be told from another.
        if new_names > 0 && self.names.len() + new_names > max_names {
            return None;
        }
        if cost > 0 && *bytes + cost > limit {
            return None;
        }
        *bytes += cost;

        let worker = self.names.intern(worker);
        let version = self.names.intern(version);
        if new_version {
            self.names.hold(version);
            self.versions.entry(hour).or_default().push(version);
        }
        let minute = self.minutes.entry(at).or_default();
        let index = minute.find(worker, version).unwrap_or_else(|index| {
            self.names.hold(worker);
            self.names.hold(version);
            // No spare capacity, so the estimate holds.
            minute.cells.reserve_exact(1);
            let cell = Cell {
                worker,
                version,
                counts: Counts::default(),
            };
            minute.cells.insert(index, cell);
            index
        });
        Some(&mut minute.cells[index].counts)
    }

    /// Counts `invocation` of `worker` in minute `at`, unless [`App::cell`]
    /// refuses it.
    fn count(
        &mut self,
        at: u64,
        worker: &str,
        version: &str,
        invocation: &Invocation,
        bytes: &mut usize,
        limits: (usize, usize),
    ) -> bool {
        let value = duration(invocation);
        let grows = |held: &Histogram| usize::from(held.grows(value));
        let Some(counts) = self.cell(at, worker, version, grows, bytes, limits) else {
            return false;
        };
        counts.add(invocation);
        if failed(invocation) {
            let (kind, message) = match &invocation.error {
                Some(error) => (&*error.kind, &*error.message),
                None if invocation.ok => (HTTP_5XX, ""),
                None => (OTHER, ""),
            };
            self.errors(at / 60, bytes, limits.0, |errors, room| {
                errors.record(kind, message, room)
            });
        }
        self.changed(at);
        true
    }
}

struct Store {
    apps: BTreeMap<String, App>,
    /// The incarnations deleted lately, and the minute each was.
    deleted: BTreeMap<(String, u64), u64>,
    /// By App, its incarnation and the minute its figures are kept from: when
    /// it was first tracked, or what is stored of it says. Beside `apps`, as
    /// an App with nothing left there is still tracked.
    since: BTreeMap<String, (u64, u64)>,
    /// The estimated memory `apps` takes.
    bytes: usize,
    limit: usize,
    /// How many names each App may have, [`MAX_NAMES`] but in tests.
    max_names: usize,
    /// The minute old cells were last removed in.
    expired: u64,
}

impl Store {
    /// Removes what is too old, once a minute at most.
    fn expire(&mut self, now: u64) {
        // Not `<=`: a clock set back must not stop the expiry.
        if now == self.expired {
            return;
        }
        self.expired = now;
        let oldest = now.saturating_sub(RETAINED_MINUTES);
        let bytes = &mut self.bytes;
        self.apps.retain(|name, app| {
            app.expire(oldest, bytes);
            let kept = !app.is_empty(oldest);
            if !kept {
                *bytes -= app.bytes(name);
            }
            kept
        });
        self.deleted.retain(|_, at| *at + DELETED_MINUTES > now);
    }

    /// The incarnation `source` belongs to, unless it was deleted or a later
    /// one has been counted. An earlier one's figures are removed.
    fn app(&mut self, name: &str, created: u64) -> Option<(&mut App, &mut usize, (usize, usize))> {
        if self.deleted.contains_key(&(name.to_owned(), created)) {
            return None;
        }
        let current = self.apps.get(name).map(|app| app.created);
        if current.is_some_and(|current| current > created) {
            return None;
        }
        self.keep_since(name, created, self.expired);
        if current != Some(created) {
            self.forget(name);
            let app = App {
                created,
                minutes: BTreeMap::new(),
                versions: BTreeMap::new(),
                instances: BTreeMap::new(),
                errors: BTreeMap::new(),
                names: Names::default(),
                unsaved: BTreeSet::new(),
                unfolded: BTreeSet::new(),
                partial: BTreeSet::new(),
                exporter_at: None,
            };
            self.bytes += app.bytes(name);
            self.apps.insert(name.to_owned(), app);
        }
        let app = self.apps.get_mut(name)?;
        Some((app, &mut self.bytes, (self.limit, self.max_names)))
    }

    /// Notes that figures of the incarnation `created` of App `name` are kept
    /// from `minute`, unless they are from earlier.
    fn keep_since(&mut self, name: &str, created: u64, minute: u64) {
        match self.since.get_mut(name) {
            Some((held, since)) if *held == created => *since = (*since).min(minute),
            Some((held, _)) if *held > created => {}
            _ => {
                self.since.insert(name.to_owned(), (created, minute));
            }
        }
    }

    fn forget(&mut self, name: &str) {
        if let Some(app) = self.apps.remove(name) {
            self.bytes -= app.bytes(name);
        }
    }
}

/// A Worker and a Version of it.
pub type SeriesKey = (Arc<str>, Arc<str>);

/// An Instance as it was sampled; one restarted as another Version or with
/// another Ceiling is told apart.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstanceKey {
    pub generation: u64,
    pub version: Arc<str>,
    pub ceiling_mb: u32,
}

/// One incarnation's figures over a range.
#[derive(Default)]
pub struct Read {
    /// By Worker and Version, each minute counted, in order.
    pub series: BTreeMap<SeriesKey, Vec<(u64, Counts)>>,
    /// Each minute sampled, in order, whichever Worker was asked for.
    pub instances: BTreeMap<InstanceKey, Vec<(u64, Usage)>>,
    pub dropped: u64,
    pub exporter: bool,
    /// What the errors were in each hour that begins in the range, whichever
    /// Worker was asked for.
    pub errors: Vec<Errors>,
    /// The first minute with a cell of any of the App's Workers.
    pub since: Option<u64>,
    /// The first minute of the oldest hour an answer too large for all its
    /// hours holds: nothing is known of the ones before.
    pub cut: Option<u64>,
}

impl Read {
    /// What `hours` counted from the hour `first` on, of `worker` alone when
    /// one is named, each point at its hour's first minute. Of the hour before,
    /// only workerd's warning counts. Past [`MAX_ANSWER_CELLS`] the oldest hours are
    /// left out.
    pub fn hourly(hours: Slices, first: u64, worker: Option<&str>) -> Self {
        let mut read = Self::default();
        let mut cells = 0;
        let mut oldest = u64::MAX;
        for (hour, slice) in hours.into_iter().rev() {
            if hour < first {
                read.exporter |= slice.exporter;
                continue;
            }
            cells += slice.cells.len();
            if cells > MAX_ANSWER_CELLS {
                read.cut = Some(oldest);
                break;
            }
            oldest = hour.saturating_mul(60);
            read.dropped += u64::from(slice.dropped);
            read.exporter |= slice.exporter;
            read.errors.push(slice.errors);
            if !slice.cells.is_empty() {
                read.since = Some(hour * 60);
            }
            cells += slice.instances.len();
            for (key, usage) in slice.instances {
                let points = read.instances.entry(key).or_default();
                points.push((hour * 60, usage));
            }
            for (key, counts) in slice.cells {
                if worker.is_none_or(|worker| *key.0 == *worker) {
                    let points = read.series.entry(key).or_default();
                    points.push((hour * 60, counts));
                }
            }
        }
        for points in read.series.values_mut() {
            points.reverse();
        }
        for points in read.instances.values_mut() {
            points.reverse();
        }
        read
    }
}

/// Every App's metrics. Clones share them. Each call holds the lock briefly
/// and never across an await.
#[derive(Clone)]
pub struct Metrics(Arc<Mutex<Store>>);

impl Default for Metrics {
    fn default() -> Self {
        Self::with_limit(LIMIT)
    }
}

impl Metrics {
    pub(super) fn with_limit(limit: usize) -> Self {
        Self::with_limits(limit, MAX_NAMES)
    }

    fn with_limits(limit: usize, max_names: usize) -> Self {
        let store = Store {
            apps: BTreeMap::new(),
            deleted: BTreeMap::new(),
            since: BTreeMap::new(),
            bytes: 0,
            limit,
            max_names,
            expired: 0,
        };
        Self(Arc::new(Mutex::new(store)))
    }

    fn lock(&self, now_ms: u64) -> MutexGuard<'_, Store> {
        let mut store = self.0.lock().unwrap();
        store.expire(now_ms / 60_000);
        store
    }

    /// Keeps figures of the incarnation `created` of App `name` from now on,
    /// if it didn't already. The minute it makes is stored, and with it since
    /// when, so that a restart doesn't move that later.
    pub fn track(&self, name: &str, created: u64) {
        self.track_at(now_ms(), name, created);
    }

    pub(super) fn track_at(&self, now: u64, name: &str, created: u64) {
        if let Some((app, bytes, _)) = self.lock(now).app(name, created) {
            app.minute(now / 60_000, bytes);
        }
    }

    /// Notes that what is stored of the incarnation says its figures are kept
    /// from `minute`.
    pub fn keep_since(&self, name: &str, created: u64, minute: u64) {
        let mut store = self.0.lock().unwrap();
        if !store.deleted.contains_key(&(name.to_owned(), created)) {
            store.keep_since(name, created, minute);
        }
    }

    /// The minute figures of the incarnation are kept from, once it is tracked.
    pub fn since(&self, name: &str, created: u64) -> Option<u64> {
        let store = self.0.lock().unwrap();
        let &(held, since) = store.since.get(name)?;
        (held == created).then_some(since)
    }

    /// Counts a batch's invocations.
    pub fn record(&self, source: &Source, invocations: &[Invocation]) {
        self.record_at(now_ms(), source, invocations);
    }

    pub(super) fn record_at(&self, now: u64, source: &Source, invocations: &[Invocation]) {
        self.record_between(now, source, invocations, || {});
    }

    /// [`Metrics::record_at`], calling `between` each time it has let go of the
    /// lock with more to count.
    fn record_between(
        &self,
        now: u64,
        source: &Source,
        invocations: &[Invocation],
        mut between: impl FnMut(),
    ) {
        if invocations.is_empty() {
            return;
        }
        // A large batch takes the lock anew for each piece, so that no other
        // App's Instance, sample or read waits for all of it.
        let mut refused = false;
        for (piece, invocations) in invocations.chunks(PIECE_INVOCATIONS).enumerate() {
            if piece > 0 {
                between();
                // The lock isn't fair: let a waiter have it first.
                std::thread::yield_now();
            }
            let mut store = self.lock(now);
            // Deleted or replaced between two pieces: nothing more counts.
            let Some((app, bytes, limits)) = store.app(&source.app, source.created) else {
                return;
            };
            let mut newly_refused = false;
            for invocation in invocations {
                let Some(worker) = source.workers.get(invocation.worker) else {
                    continue;
                };
                // The Instance says when it ended; take that only when it is
                // about now, so no App writes outside the minutes it lived.
                let ended = invocation.ended_ms;
                let recent = ended >= now.saturating_sub(MAX_AGE_MS) && ended <= now + MAX_AHEAD_MS;
                let at = if recent { ended } else { now } / 60_000;
                let counted = app.count(at, worker, &source.version, invocation, bytes, limits);
                newly_refused |= !counted && !refused;
            }
            // Once for the batch, however many pieces had no room.
            if newly_refused {
                app.minute(now / 60_000, bytes).drop_batch();
                refused = true;
            }
        }
    }

    /// One cgroup sample of the Instance `source` names, whose Ceiling is
    /// `ceiling_mb`: CPU in thousandths of a percent of one core since the
    /// sample before, and the memory it takes now.
    pub fn sample(&self, source: &Source, ceiling_mb: u64, cpu_milli_percent: u64, memory: u64) {
        self.sample_at(now_ms(), source, ceiling_mb, cpu_milli_percent, memory);
    }

    pub(super) fn sample_at(
        &self,
        now: u64,
        source: &Source,
        ceiling_mb: u64,
        cpu_milli_percent: u64,
        memory: u64,
    ) {
        let cpu = u32::try_from(cpu_milli_percent).unwrap_or(u32::MAX);
        let usage = Usage {
            samples: 1,
            cpu_sum: u64::from(cpu),
            cpu_max: cpu,
            memory_sum: memory,
            memory_max: memory,
        };
        if let Some((app, bytes, limits)) = self.lock(now).app(&source.app, source.created) {
            let ceiling = u32::try_from(ceiling_mb).unwrap_or(u32::MAX);
            let _ = app.sample(
                now / 60_000,
                (source.generation, &source.version, ceiling),
                &usage,
                bytes,
                limits,
            );
            app.changed(now / 60_000);
        }
    }

    /// A batch organismd received or was offered and did not count.
    pub fn dropped(&self, source: &Source) {
        self.dropped_at(now_ms(), source);
    }

    fn dropped_at(&self, now: u64, source: &Source) {
        if let Some((app, bytes, _)) = self.lock(now).app(&source.app, source.created) {
            app.minute(now / 60_000, bytes).drop_batch();
        }
    }

    /// workerd said its own export queue was full, so spans never arrived.
    pub fn exporter_dropped(&self, source: &Source) {
        self.exporter_dropped_at(now_ms(), source);
    }

    fn exporter_dropped_at(&self, now: u64, source: &Source) {
        if let Some((app, bytes, _)) = self.lock(now).app(&source.app, source.created) {
            app.minute(now / 60_000, bytes).exporter = true;
            app.exporter_at = app.exporter_at.max(Some(now / 60_000));
        }
    }

    /// Removes the figures of App `name`'s incarnation `created`, which was
    /// deleted, and counts nothing more for it.
    pub fn remove(&self, name: &str, created: u64) {
        self.remove_at(now_ms(), name, created);
    }

    fn remove_at(&self, now: u64, name: &str, created: u64) {
        let mut store = self.lock(now);
        if (store.apps.get(name)).is_some_and(|app| app.created <= created) {
            store.forget(name);
        }
        if (store.since.get(name)).is_some_and(|&(held, _)| held <= created) {
            store.since.remove(name);
        }
        store
            .deleted
            .insert((name.to_owned(), created), now / 60_000);
    }

    /// The App incarnations with hours to store or to roll up.
    pub fn changed(&self, now: u64) -> Vec<(String, u64)> {
        let store = self.lock(now);
        (store.apps.iter())
            .filter(|(_, app)| {
                !app.unsaved.is_empty() || app.unfolded.iter().any(|&hour| complete(hour, now))
            })
            .map(|(name, app)| (name.clone(), app.created))
            .collect()
    }

    /// The hours to copy now: those that changed, and those that are complete
    /// and not yet rolled up.
    pub fn due_hours(&self, now: u64, name: &str, created: u64) -> Vec<u64> {
        let store = self.lock(now);
        let Some(app) = (store.apps.get(name)).filter(|app| app.created == created) else {
            return Vec::new();
        };
        let finished = app.unfolded.iter().filter(|&&hour| complete(hour, now));
        let due: BTreeSet<u64> = app.unsaved.iter().chain(finished).copied().collect();
        due.into_iter().collect()
    }

    /// A copy of `hour`'s minutes to store, and whether it changed since the
    /// last copy, which it now has not; a complete hour counts as rolled up.
    /// `None` for an hour that may not replace what is stored.
    pub fn take_hour(
        &self,
        now: u64,
        name: &str,
        created: u64,
        hour: u64,
    ) -> Option<(Slices, bool)> {
        let mut store = self.lock(now);
        let whole = hour * 60 >= (now / 60_000).saturating_sub(RETAINED_MINUTES);
        let app = (store.apps.get_mut(name)).filter(|app| app.created == created)?;
        let changed = app.unsaved.remove(&hour);
        if complete(hour, now) {
            app.unfolded.remove(&hour);
        }
        (whole && !app.partial.contains(&hour)).then(|| (copy_hour(app, hour), changed))
    }

    /// Undoes [`Metrics::take_hour`] for an hour that wasn't stored.
    pub fn keep_hour(&self, name: &str, created: u64, hour: u64) {
        let mut store = self.0.lock().unwrap();
        if let Some(app) = (store.apps.get_mut(name)).filter(|app| app.created == created) {
            app.unsaved.insert(hour);
            app.unfolded.insert(hour);
        }
    }

    /// `hour`'s minutes as they are, as much of it as is still in memory.
    pub fn hour(&self, now: u64, name: &str, created: u64, hour: u64) -> Slices {
        let store = self.lock(now);
        let app = (store.apps.get(name)).filter(|app| app.created == created);
        app.map(|app| copy_hour(app, hour)).unwrap_or_default()
    }

    /// Adds the stored minutes of `hour` to what was counted since, to be done
    /// once for each. An hour that doesn't fit under the limit keeps what is
    /// stored, and `false` says so.
    pub fn load_hour(
        &self,
        now: u64,
        name: &str,
        created: u64,
        hour: u64,
        slices: &Slices,
    ) -> bool {
        let mut whole = true;
        let oldest = (now / 60_000).saturating_sub(RETAINED_MINUTES);
        let mut store = self.lock(now);
        // Older than memory keeps, it may still cover the hour after it.
        let warned = slices.iter().rev().find(|(_, slice)| slice.exporter);
        if let Some((&at, _)) = warned
            && let Some((app, ..)) = store.app(name, created)
        {
            app.exporter_at = app.exporter_at.max(Some(at));
        }
        for (&at, slice) in slices.range(oldest..) {
            let Some((app, bytes, limits)) = store.app(name, created) else {
                break;
            };
            let mut refused = false;
            for ((worker, version), counts) in &slice.cells {
                let grows = |held: &Histogram| held.missing(&counts.duration);
                match app.cell(at, worker, version, grows, bytes, limits) {
                    Some(cell) => cell.merge(counts),
                    None => refused = true,
                }
            }
            if slice.dropped > 0 || slice.exporter {
                // Not [`App::minute`]: what is stored already is not to be
                // stored again.
                let minute = app.minutes.entry(at).or_insert_with(|| {
                    *bytes += MINUTE_BYTES;
                    Minute::default()
                });
                minute.dropped = minute.dropped.saturating_add(slice.dropped);
                minute.exporter |= slice.exporter;
            }
            for (key, usage) in &slice.instances {
                let instance = (key.generation, &*key.version, key.ceiling_mb);
                refused |= !app.sample(at, instance, usage, bytes, limits);
            }
            if slice.errors != Errors::default() {
                refused |= !app.errors(hour, bytes, limits.0, |errors, room| {
                    errors.merge(&slice.errors, room)
                });
            }
            app.unfolded.insert(hour);
            if refused {
                app.partial.insert(hour);
                whole = false;
            }
        }
        whole
    }

    /// A copy of what the incarnation `created` of App `name` counted from
    /// `since_ms` on, of `worker` alone when one is named. Drops are the
    /// App's, whichever Worker is asked for. The lock is held for a piece at a
    /// time, and an incarnation deleted meanwhile reads as nothing.
    pub fn read(
        &self,
        now: u64,
        name: &str,
        created: u64,
        since_ms: u64,
        worker: Option<&str>,
    ) -> Read {
        self.read_between(now, name, created, since_ms, worker, || {})
    }

    /// [`Metrics::read`], calling `between` each time it has let go of the
    /// lock with more to copy.
    fn read_between(
        &self,
        now: u64,
        name: &str,
        created: u64,
        since_ms: u64,
        worker: Option<&str>,
        mut between: impl FnMut(),
    ) -> Read {
        // Up to the minute an end [`MAX_AHEAD_MS`] ahead may lie in; a clock
        // set back leaves later ones.
        let (mut next, last) = (since_ms.div_ceil(60_000), (now + MAX_AHEAD_MS) / 60_000);
        // An hour's errors count whole or not at all.
        let first_hour = since_ms.div_ceil(HOUR_MS);
        let gone = (name.to_owned(), created);
        let mut read = Read::default();
        let mut piece = Vec::new();
        let mut sampled = Vec::new();
        let mut store = self.lock(now);
        let (first, app) = (next, store.apps.get(name));
        read.exporter = (app.filter(|app| app.created == created))
            .and_then(|app| app.exporter_at)
            .is_some_and(|at| (first.saturating_sub(EXPORTER_MINUTES)..=last).contains(&at));
        while next <= last {
            if store.deleted.contains_key(&gone) {
                return Read::default();
            }
            // Its every minute grew too old, so what was copied stands.
            let Some(app) = store.apps.get(name) else {
                break;
            };
            if app.created != created {
                return Read::default();
            }
            // A name's id may change between pieces, so look it up in each.
            let wanted = worker.map(|worker| app.names.id(worker));
            // A piece ends before the hour whose samples would make it too
            // many; one hour's never do.
            let mut end = last + 1;
            let mut samples = 0;
            for (&(hour, ..), of_hour) in app.instances.range(hours(next / 60..u64::MAX)) {
                samples += of_hour.len();
                if samples > PIECE_CELLS {
                    end = (hour * 60).clamp(next + 1, last + 1);
                    break;
                }
            }
            for (minutes, (&at, minute)) in app.minutes.range(next..end).enumerate() {
                if minutes == PIECE_MINUTES || piece.len() >= PIECE_CELLS {
                    end = at;
                    break;
                }
                read.dropped += u64::from(minute.dropped);
                read.exporter |= minute.exporter;
                if !minute.cells.is_empty() {
                    read.since.get_or_insert(at);
                }
                for cell in &minute.cells {
                    if wanted.is_some_and(|wanted| wanted != Some(cell.worker)) {
                        continue;
                    }
                    let worker = app.names.name(cell.worker).clone();
                    let version = app.names.name(cell.version).clone();
                    piece.push((at, (worker, version), cell.counts.clone()));
                }
            }
            let kept = app.instances.range(hours(next / 60..end.div_ceil(60)));
            for (&(_, generation, version, ceiling_mb), samples) in kept {
                for &(at, usage) in samples.iter().filter(|(at, _)| (next..end).contains(at)) {
                    let key = InstanceKey {
                        generation,
                        version: app.names.name(version).clone(),
                        ceiling_mb,
                    };
                    sampled.push((at, key, usage));
                }
            }
            next = end;
            if next > last {
                let kept = app.errors.range(first_hour..);
                read.errors = kept.map(|(_, errors)| errors.clone()).collect();
            }
            drop(store);
            for (at, key, counts) in piece.drain(..) {
                read.series.entry(key).or_default().push((at, counts));
            }
            for (at, key, usage) in sampled.drain(..) {
                read.instances.entry(key).or_default().push((at, usage));
            }
            if next > last {
                break;
            }
            between();
            store = self.0.lock().unwrap();
        }
        read
    }
}

/// The minutes of `hour` that `app` holds.
fn copy_hour(app: &App, hour: u64) -> Slices {
    let mut slices: Slices = (app.minutes.range(hour * 60..(hour + 1) * 60))
        .map(|(&at, minute)| {
            let cells = (minute.cells.iter()).map(|cell| {
                let worker = app.names.name(cell.worker).clone();
                let version = app.names.name(cell.version).clone();
                ((worker, version), cell.counts.clone())
            });
            let slice = Slice {
                cells: cells.collect(),
                dropped: minute.dropped,
                exporter: minute.exporter,
                ..Slice::default()
            };
            (at, slice)
        })
        .collect();
    if let Some(errors) = app.errors.get(&hour) {
        // Kept per hour: they go with the hour's first slice.
        let first = slices.keys().next().copied().unwrap_or(hour * 60);
        slices.entry(first).or_default().errors = errors.clone();
    }
    let sampled = app.instances.range(hours(hour..hour + 1));
    for (&(_, generation, version, ceiling_mb), samples) in sampled {
        let key = InstanceKey {
            generation,
            version: app.names.name(version).clone(),
            ceiling_mb,
        };
        for &(at, usage) in samples {
            let slice = slices.entry(at).or_default();
            slice.instances.insert(key.clone(), usage);
        }
    }
    slices
}

#[cfg(test)]
mod tests {
    use super::super::Trigger;
    use super::super::errors::Failure;
    use super::*;

    /// The start of a minute, late enough that a day fits before it.
    const NOW: u64 = 30_000_000 * 60_000;
    const MINUTE: u64 = NOW / 60_000;

    fn source(created: u64, version: &str) -> Source {
        Source {
            app: "shop".into(),
            created,
            generation: 1,
            version: version.into(),
            workers: vec!["shop".into(), "api".into()],
        }
    }

    fn invocation(ended_ms: u64) -> Invocation {
        Invocation {
            worker: 0,
            trigger: Trigger::Http,
            status: Some(200),
            ok: true,
            ended_ms,
            duration_us: 1500,
            error: None,
        }
    }

    fn read(metrics: &Metrics, created: u64) -> Read {
        metrics.read(NOW, "shop", created, 0, None)
    }

    fn total(read: &Read) -> u64 {
        let points = read.series.values().flatten();
        points.map(|(_, counts)| u64::from(counts.count)).sum()
    }

    fn bytes(metrics: &Metrics) -> (usize, usize) {
        let store = metrics.0.lock().unwrap();
        for app in store.apps.values() {
            // What the estimate can't see: room held for nothing.
            for minute in app.minutes.values() {
                assert_eq!(minute.cells.capacity(), minute.cells.len());
            }
            assert_eq!(app.names.names.len(), app.names.ids.len());
            for samples in app.instances.values() {
                assert_eq!(samples.capacity(), samples.len());
            }
        }
        let actual = store.apps.iter().map(|(name, app)| app.bytes(name)).sum();
        (store.bytes, actual)
    }

    #[test]
    fn an_answer_too_large_says_the_oldest_hour_it_holds() {
        let slice = || Slice {
            cells: (0..MAX_ANSWER_CELLS * 3 / 4)
                .map(|n| ((n.to_string().into(), "v1".into()), Counts::default()))
                .collect(),
            ..Default::default()
        };
        let hours = Slices::from([(1, slice()), (2, slice())]);
        assert_eq!(Read::hourly(hours, 1, None).cut, Some(2 * 60));
        assert_eq!(
            Read::hourly(Slices::from([(2, slice())]), 1, None).cut,
            None
        );
    }

    #[test]
    fn invocations_merge_into_a_cell_per_worker_version_and_minute() {
        let metrics = Metrics::default();
        let answer = |status, ok, trigger, duration_us| Invocation {
            status,
            ok,
            trigger,
            duration_us,
            ..invocation(NOW)
        };
        metrics.record_at(
            NOW,
            &source(1, "v1"),
            &[
                invocation(NOW),
                answer(Some(503), true, Trigger::Http, 0),
                answer(None, false, Trigger::Cron, u64::MAX),
                answer(Some(404), true, Trigger::Service, 1500),
                Invocation {
                    worker: 1,
                    ..invocation(NOW - 60_000)
                },
                Invocation {
                    worker: 9,
                    ..invocation(NOW)
                },
            ],
        );
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);

        let read = read(&metrics, 1);
        let shop = &read.series[&("shop".into(), "v1".into())];
        assert_eq!(shop.len(), 1);
        let (minute, counts) = &shop[0];
        assert_eq!(*minute, MINUTE);
        assert_eq!((counts.count, counts.errors), (5, 2));
        assert_eq!(counts.triggers, [3, 1, 0, 1, 0]);
        assert_eq!(counts.statuses, [0, 2, 0, 1, 1, 1]);
        let mut expected = Histogram::default();
        for value in [1500, 0, MAX_DURATION_US, 1500, 1500] {
            expected.record(value);
        }
        assert_eq!(counts.duration, expected);
        assert_eq!(read.series[&("api".into(), "v1".into())][0].0, MINUTE - 1);
        assert_eq!(read.dropped, 0);

        let api = metrics.read(NOW, "shop", 1, 0, Some("api"));
        assert_eq!(total(&api), 1);
        assert_eq!(total(&metrics.read(NOW, "shop", 1, NOW, None)), 5);
    }

    #[test]
    fn an_end_that_is_not_about_now_is_counted_when_received() {
        let metrics = Metrics::default();
        let ends = [NOW - MAX_AGE_MS, NOW - MAX_AGE_MS - 1, NOW + 5001, 0];
        metrics.record_at(NOW, &source(1, "v1"), &ends.map(invocation));
        let read = read(&metrics, 1);
        let points = &read.series[&("shop".into(), "v1".into())];
        let counted = points.iter().map(|(at, counts)| (*at, counts.count));
        assert_eq!(counted.collect::<Vec<_>>(), [(MINUTE - 5, 1), (MINUTE, 3)]);
    }

    #[test]
    fn an_hour_counts_eight_versions_apart_and_the_rest_together() {
        let metrics = Metrics::default();
        for version in 0..11 {
            metrics.record_at(NOW, &source(1, &format!("v{version}")), &[invocation(NOW)]);
        }
        metrics.record_at(NOW, &source(1, "v0"), &[invocation(NOW)]);
        let read = read(&metrics, 1);
        assert_eq!(read.series.len(), 9);
        assert_eq!(read.series[&("shop".into(), OTHER.into())][0].1.count, 3);
        assert_eq!(read.series[&("shop".into(), "v0".into())][0].1.count, 2);

        // The next hour starts afresh.
        let later = NOW + 3_600_000;
        metrics.record_at(later, &source(1, "v10"), &[invocation(later)]);
        let read = metrics.read(later, "shop", 1, 0, None);
        assert!(read.series.contains_key(&("shop".into(), "v10".into())));
    }

    #[test]
    fn past_the_limit_nothing_grows_and_the_batch_counts_as_dropped() {
        let metrics = Metrics::with_limit(2048);
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        for n in 1..=200 {
            let slower = Invocation {
                duration_us: 1 << (n % 40),
                worker: n % 2,
                ..invocation(NOW - 60_000 * (n as u64 % 5))
            };
            metrics.record_at(NOW, &source(1, "v1"), &[slower]);
        }
        // What needs no more memory is still counted.
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        let read = read(&metrics, 1);
        assert!(read.dropped > 0);
        assert_eq!(total(&read) + read.dropped, 202);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
        // Only the drops' minute may pass the limit.
        assert!(estimated <= 2048 + MINUTE_BYTES, "{estimated}");
    }

    #[test]
    fn a_batch_counted_in_pieces_is_counted_whole_and_dropped_once() {
        let metrics = Metrics::default();
        let batch = vec![invocation(NOW); 2 * PIECE_INVOCATIONS + 1];
        metrics.record_at(NOW, &source(1, "v1"), &batch);
        assert_eq!(total(&read(&metrics, 1)), batch.len() as u64);

        // No room for the second Worker's cell, in any piece.
        let metrics = Metrics::with_limit(APP_BYTES + 1024);
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        metrics.0.lock().unwrap().limit = 0;
        let other = Invocation {
            worker: 1,
            ..invocation(NOW)
        };
        let batch = vec![other; 2 * PIECE_INVOCATIONS + 1];
        metrics.record_at(NOW, &source(1, "v1"), &batch);
        assert_eq!(read(&metrics, 1).dropped, 1);
    }

    #[test]
    fn a_batch_lets_go_of_the_lock_between_its_pieces() {
        let batch = vec![invocation(NOW); 3 * PIECE_INVOCATIONS];
        // What happens after the first of the three pieces.
        let after_one = |happens: &dyn Fn(&Metrics)| {
            let metrics = Metrics::default();
            let mut turns = 0;
            metrics.record_between(NOW, &source(1, "v1"), &batch, || {
                assert!(metrics.0.try_lock().is_ok(), "the lock is held");
                if turns == 0 {
                    happens(&metrics);
                }
                turns += 1;
            });
            assert!(turns > 0, "counted in one piece");
            let (estimated, actual) = bytes(&metrics);
            assert_eq!(estimated, actual);
            metrics
        };

        let deleted = after_one(&|metrics| metrics.remove_at(NOW, "shop", 1));
        assert_eq!(bytes(&deleted), (0, 0));

        let replaced = after_one(&|metrics| {
            metrics.record_at(NOW, &source(2, "v2"), &[invocation(NOW)]);
        });
        assert_eq!(total(&read(&replaced, 1)), 0);
        assert_eq!(total(&read(&replaced, 2)), 1);

        // A read two days on finds the first piece too old.
        let expired = after_one(&|metrics| {
            metrics.read(NOW + 2 * RETAINED_MINUTES * 60_000, "shop", 1, 0, None);
        });
        assert_eq!(total(&read(&expired, 1)), 2 * PIECE_INVOCATIONS as u64);
    }

    #[test]
    fn minutes_older_than_a_day_go() {
        let metrics = Metrics::default();
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        let day = RETAINED_MINUTES * 60_000;
        assert_eq!(total(&metrics.read(NOW + day, "shop", 1, 0, None)), 1);
        let gone = metrics.read(NOW + day + 60_000, "shop", 1, 0, None);
        assert_eq!(total(&gone), 0);
        assert_eq!(bytes(&metrics), (0, 0));
    }

    #[test]
    fn drops_are_counted_per_minute() {
        let metrics = Metrics::default();
        metrics.dropped_at(NOW - 120_000, &source(1, "v1"));
        metrics.dropped_at(NOW, &source(1, "v1"));
        metrics.exporter_dropped_at(NOW - 120_000, &source(1, "v1"));
        let all = read(&metrics, 1);
        assert_eq!((all.dropped, all.exporter), (2, true));
        let recent = metrics.read(NOW, "shop", 1, NOW - 60_000, None);
        // workerd's warning stands for the hour after it.
        assert_eq!((recent.dropped, recent.exporter), (1, true));
        let later = metrics.read(NOW, "shop", 1, NOW - 59 * 60_000, None);
        assert!(later.exporter);
        let since = NOW + 59 * 60_000;
        assert!(!metrics.read(since, "shop", 1, since, None).exporter);
    }

    #[test]
    fn a_warning_of_workerds_outlives_its_minute_by_an_hour() {
        let metrics = Metrics::default();
        metrics.exporter_dropped_at(NOW, &source(1, "v1"));
        let after = |minutes: u64| {
            let now = NOW + (RETAINED_MINUTES + minutes) * 60_000;
            let since = now - RETAINED_MINUTES * 60_000;
            metrics.read(now, "shop", 1, since, None).exporter
        };
        assert!(after(59));
        assert!(!after(61));
        assert_eq!(bytes(&metrics), (0, 0));
    }

    #[test]
    fn figures_are_kept_from_when_the_app_was_first_tracked() {
        let metrics = Metrics::default();
        assert_eq!(metrics.since("shop", 1), None);
        metrics.track_at(NOW, "shop", 1);
        metrics.record_at(NOW + 60_000, &source(1, "v1"), &[invocation(NOW + 60_000)]);
        assert_eq!(metrics.since("shop", 1), Some(MINUTE));
        // What is stored may know of an earlier start.
        metrics.keep_since("shop", 1, MINUTE - 100);
        metrics.keep_since("shop", 1, MINUTE);
        assert_eq!(metrics.since("shop", 1), Some(MINUTE - 100));
        // It stays when nothing is left in memory.
        metrics.read(NOW + 100 * 3_600_000, "shop", 1, 0, None);
        assert_eq!(bytes(&metrics), (0, 0));
        assert_eq!(metrics.since("shop", 1), Some(MINUTE - 100));
        // A later incarnation starts its own, and a deleted one keeps none.
        metrics.track_at(NOW, "shop", 2);
        assert_eq!(metrics.since("shop", 1), None);
        assert_eq!(metrics.since("shop", 2), Some(MINUTE));
        metrics.remove_at(NOW, "shop", 2);
        metrics.keep_since("shop", 2, MINUTE);
        assert_eq!(metrics.since("shop", 2), None);
    }

    #[test]
    fn a_new_incarnation_never_sees_the_old_ones_figures() {
        let metrics = Metrics::default();
        let count = |created| {
            metrics.record_at(NOW, &source(created, "v1"), &[invocation(NOW)]);
        };
        count(1);
        assert_eq!(total(&read(&metrics, 2)), 0);
        count(2);
        // A late batch of the earlier one changes nothing.
        count(1);
        assert_eq!(total(&read(&metrics, 1)), 0);
        assert_eq!(total(&read(&metrics, 2)), 1);

        metrics.remove_at(NOW, "shop", 2);
        count(2);
        metrics.dropped_at(NOW, &source(2, "v1"));
        assert_eq!(total(&read(&metrics, 2)), 0);
        assert_eq!(bytes(&metrics), (0, 0));
        count(3);
        assert_eq!(total(&read(&metrics, 3)), 1);
    }

    fn names(metrics: &Metrics) -> usize {
        metrics.0.lock().unwrap().apps["shop"].names.len()
    }

    #[test]
    fn ids_wrap_around_past_those_in_use() {
        let mut names = Names::default();
        let kept = names.intern("kept");
        let freed = names.intern("freed");
        names.hold(freed);
        assert_eq!(names.release(freed), name_bytes("freed"));
        names.next = u16::MAX;
        assert_eq!(names.intern("last"), u16::MAX);
        assert_eq!(names.intern("again"), freed);
        assert_eq!((&**names.name(kept), names.len()), ("kept", 3));
    }

    #[test]
    fn a_name_nothing_refers_to_gives_up_its_id() {
        // Room for one Worker, eight Versions and `other`.
        let metrics = Metrics::with_limits(LIMIT, 10);
        for day in 0..3u64 {
            let now = NOW + day * 25 * 3_600_000;
            for version in 0..11 {
                let version = format!("d{day}v{version}");
                metrics.record_at(now, &source(1, &version), &[invocation(now)]);
            }
            let read = metrics.read(now, "shop", 1, 0, None);
            assert_eq!((total(&read), read.dropped), (11, 0));
            assert_eq!(read.series.len(), 9);
            let newest = format!("d{day}v7");
            assert!(read.series.contains_key(&("shop".into(), newest.into())));
            assert_eq!(names(&metrics), 10);
            let (estimated, actual) = bytes(&metrics);
            assert_eq!(estimated, actual);
        }
        metrics.read(NOW + 100 * 3_600_000, "shop", 1, 0, None);
        assert_eq!(bytes(&metrics), (0, 0));
    }

    #[test]
    fn a_name_without_an_id_is_refused_and_counted_as_dropped() {
        let metrics = Metrics::with_limits(LIMIT, 3);
        for version in ["v1", "v2", "v3", "v1"] {
            metrics.record_at(NOW, &source(1, version), &[invocation(NOW)]);
        }
        let other_worker = Invocation {
            worker: 1,
            ..invocation(NOW)
        };
        metrics.record_at(NOW, &source(1, "v1"), &[other_worker]);
        let read = read(&metrics, 1);
        assert_eq!((total(&read), read.dropped), (3, 2));
        assert_eq!(read.series[&("shop".into(), "v1".into())][0].1.count, 2);
        assert_eq!(names(&metrics), 3);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
    }

    fn instance(generation: u64, version: &str) -> Source {
        Source {
            generation,
            ..source(1, version)
        }
    }

    #[test]
    fn samples_merge_into_a_minute_of_each_instance() {
        let metrics = Metrics::default();
        let (old, new) = (instance(1, "v1"), instance(2, "v2"));
        metrics.sample_at(NOW, &old, 256, 3_000, 90);
        metrics.sample_at(NOW + 5_000, &old, 256, 12_000, 70);
        metrics.sample_at(NOW + 5_000, &new, 512, 1_000, 10);
        metrics.sample_at(NOW + 60_000, &old, 256, 0, 40);

        let read = metrics.read(NOW + 60_000, "shop", 1, 0, Some("api"));
        let series: Vec<_> = read.instances.iter().collect();
        assert_eq!(series.len(), 2);
        let (key, points) = series[0];
        assert_eq!(
            (key.generation, &*key.version, key.ceiling_mb),
            (1, "v1", 256)
        );
        let first = Usage {
            samples: 2,
            cpu_sum: 15_000,
            cpu_max: 12_000,
            memory_sum: 160,
            memory_max: 90,
        };
        assert_eq!(points[0], (MINUTE, first));
        assert_eq!((points[1].0, points[1].1.samples), (MINUTE + 1, 1));
        assert_eq!(series[1].0.generation, 2);
        assert_eq!(series[1].1[0].1.memory_max, 10);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
    }

    /// A crash restart goes on under its generation, maybe as another Version.
    #[test]
    fn a_restarted_instance_goes_on_in_its_series_unless_it_changed() {
        let metrics = Metrics::default();
        metrics.sample_at(NOW, &instance(1, "v1"), 256, 5_000, 90);
        metrics.sample_at(NOW + 60_000, &instance(1, "v1"), 256, 5_000, 20);
        metrics.sample_at(NOW + 120_000, &instance(1, "v2"), 256, 5_000, 20);
        let read = metrics.read(NOW + 120_000, "shop", 1, 0, None);
        let points = read.instances.values().map(Vec::len);
        assert_eq!(points.collect::<Vec<_>>(), [2, 1]);
    }

    /// A candidate that failed leaves its generation to the next, and a
    /// restart may work out another Ceiling, both within a minute.
    #[test]
    fn one_generation_as_two_versions_or_ceilings_never_blends() {
        let metrics = Metrics::default();
        metrics.sample_at(NOW, &instance(1, "v1"), 256, 1, 1);
        metrics.sample_at(NOW, &instance(1, "v2"), 256, 1, 2);
        metrics.sample_at(NOW, &instance(1, "v2"), 512, 1, 3);
        let read = read(&metrics, 1);
        let memory = read.instances.values().map(|points| points[0].1.memory_max);
        let mut memory: Vec<_> = memory.collect();
        memory.sort();
        assert_eq!(memory, [1, 2, 3]);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
    }

    #[test]
    fn an_hour_keeps_sixteen_instances() {
        let metrics = Metrics::default();
        for generation in 0..20 {
            metrics.sample_at(NOW, &instance(generation, "v1"), 256, 1, 1);
        }
        let read = read(&metrics, 1);
        assert_eq!(read.instances.len(), INSTANCES_PER_HOUR);
        let later = NOW + 3_600_000;
        metrics.sample_at(later, &instance(19, "v1"), 256, 1, 1);
        let read = metrics.read(later, "shop", 1, 0, None);
        assert_eq!(read.instances.len(), INSTANCES_PER_HOUR + 1);
    }

    #[test]
    fn an_hour_whose_samples_did_not_fit_at_load_is_not_stored() {
        let from = Metrics::default();
        from.sample_at(NOW, &instance(1, "v1"), 256, 1, 1);
        let hour = NOW / HOUR_MS;
        let stored = from.hour(NOW, "shop", 1, hour);
        let metrics = Metrics::with_limit(0);
        metrics.load_hour(NOW, "shop", 1, hour, &stored);
        assert!(metrics.take_hour(NOW, "shop", 1, hour).is_none());
    }

    #[test]
    fn past_the_limit_no_sample_takes_more_memory() {
        let metrics = Metrics::with_limit(1024);
        for minute in 0..100 {
            metrics.sample_at(NOW + minute * 60_000, &instance(1, "v1"), 256, 1, 1);
        }
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
        assert!(estimated <= 1024, "{estimated}");
        // What needs no more memory is still kept.
        metrics.sample_at(NOW, &instance(1, "v1"), 256, 1, 1);
        let read = metrics.read(NOW + 100 * 60_000, "shop", 1, 0, None);
        assert_eq!(read.instances.values().next().unwrap()[0].1.samples, 2);
        assert_eq!(read.dropped, 0);
    }

    #[test]
    fn samples_go_with_their_day_and_their_incarnation() {
        let metrics = Metrics::default();
        metrics.sample_at(NOW, &instance(1, "v1"), 256, 1, 1);
        // The first of an hour's minutes goes before the rest.
        metrics.sample_at(NOW + 60_000, &instance(1, "v1"), 256, 1, 1);
        let day = NOW + (RETAINED_MINUTES + 1) * 60_000;
        let read = metrics.read(day, "shop", 1, 0, None);
        assert_eq!(read.instances.values().map(Vec::len).sum::<usize>(), 1);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
        let later = NOW + (RETAINED_MINUTES + 60) * 60_000;
        assert!(metrics.read(later, "shop", 1, 0, None).instances.is_empty());
        assert_eq!(bytes(&metrics), (0, 0));

        metrics.sample_at(later, &instance(1, "v1"), 256, 1, 1);
        metrics.remove_at(later, "shop", 1);
        metrics.sample_at(later, &instance(1, "v1"), 256, 1, 1);
        assert_eq!(bytes(&metrics), (0, 0));
    }

    /// Far under the 100 bytes a minute of one Instance is allowed.
    #[test]
    fn an_instances_minute_is_small() {
        const {
            assert!(SAMPLE_BYTES + INSTANCE_HOUR_BYTES / 60 < 100);
        }
    }

    #[test]
    fn a_read_of_samples_taken_in_pieces_misses_nothing() {
        let metrics = Metrics::default();
        let count = PIECE_CELLS as u64 / 2 + 100;
        for ago in (0..count.min(RETAINED_MINUTES)).rev() {
            let at = NOW - ago * 60_000;
            for generation in [1, 2] {
                metrics.sample_at(at, &instance(generation, "v1"), 256, 1, 1);
            }
            if ago % 7 == 0 {
                metrics.record_at(at, &source(1, "v1"), &[invocation(at)]);
            }
        }
        let mut pauses = 0;
        let read = metrics.read_between(NOW, "shop", 1, 0, None, || pauses += 1);
        assert!(pauses > 0);
        assert_eq!(total(&read), count.div_ceil(7));
        for points in read.instances.values() {
            assert_eq!(points.len() as u64, count);
            assert!(points.windows(2).all(|pair| pair[0].0 < pair[1].0));
        }
    }

    #[test]
    fn counts_stop_at_the_largest_rather_than_wrap() {
        let metrics = Metrics::default();
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        metrics.dropped_at(NOW, &source(1, "v1"));
        let full = {
            let mut store = metrics.0.lock().unwrap();
            let app = store.apps.get_mut("shop").unwrap();
            let minute = app.minutes.get_mut(&MINUTE).unwrap();
            minute.dropped = u32::MAX;
            let counts = &mut minute.cells[0].counts;
            (counts.count, counts.errors) = (u32::MAX, u32::MAX);
            counts.triggers = [u32::MAX; 5];
            counts.statuses = [u32::MAX; 6];
            counts.clone()
        };
        let failed = Invocation {
            ok: false,
            ..invocation(NOW)
        };
        metrics.record_at(NOW, &source(1, "v1"), &[failed]);
        metrics.dropped_at(NOW, &source(1, "v1"));
        let read = read(&metrics, 1);
        let counts = &read.series[&("shop".into(), "v1".into())][0].1;
        assert_eq!(
            (
                counts.count,
                counts.errors,
                counts.triggers,
                counts.statuses
            ),
            (full.count, full.errors, full.triggers, full.statuses)
        );
        assert_eq!(read.dropped, u64::from(u32::MAX));
    }

    fn failed_with(kind: &str, message: &str) -> Invocation {
        Invocation {
            ok: false,
            error: Some(Box::new(Failure {
                kind: kind.into(),
                message: message.into(),
            })),
            ..invocation(NOW)
        }
    }

    /// Each type over the hours of `read`.
    fn types(read: &Read) -> BTreeMap<String, u32> {
        let mut types = BTreeMap::new();
        for (kind, count) in read.errors.iter().flat_map(Errors::types) {
            *types.entry(kind.to_owned()).or_default() += count;
        }
        types
    }

    #[test]
    fn every_error_has_one_type_in_its_hour() {
        let metrics = Metrics::default();
        let status = |status| Invocation {
            status: Some(status),
            ..invocation(NOW)
        };
        let failed = failed_with("TypeError", "no <text>");
        let batch = [failed.clone(), failed, status(503), status(200)];
        metrics.record_at(NOW, &source(1, "v1"), &batch);
        let read = read(&metrics, 1);
        let expected = [(HTTP_5XX.to_owned(), 1), ("TypeError".to_owned(), 2)];
        assert_eq!(types(&read), BTreeMap::from(expected));
        let messages: Vec<_> = read.errors.iter().flat_map(Errors::messages).collect();
        assert_eq!(messages, [("TypeError", "no <text>", 2)]);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);

        // They are the whole App's, whichever Worker is asked for.
        let one = metrics.read(NOW, "shop", 1, 0, Some("api"));
        assert_eq!(types(&one), types(&read));
        // The range's first hour counts whole or not at all.
        let hour = NOW / HOUR_MS * HOUR_MS;
        let later = metrics.read(NOW, "shop", 1, hour + 1, None);
        assert!(types(&later).is_empty());
        assert!(!types(&metrics.read(NOW, "shop", 1, hour, None)).is_empty());

        // They go with their hour.
        let expired = NOW + (RETAINED_MINUTES + 60) * 60_000;
        metrics.read(expired, "shop", 1, 0, None);
        assert_eq!(bytes(&metrics), (0, 0));
    }

    #[test]
    fn errors_of_any_number_of_types_and_messages_stay_within_the_estimate() {
        let limit = 64 * 1024;
        let metrics = Metrics::with_limit(limit);
        for i in 0..5_000 {
            let kind = format!("{}Error", "A".repeat(1 + i % 30));
            let failed = failed_with(&kind, &format!("{i} {}", "m".repeat(100)));
            metrics.record_at(NOW, &source(1, "v1"), &[failed]);
        }
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
        assert!(estimated <= limit, "{estimated}");
        let read = read(&metrics, 1);
        assert_eq!(types(&read).values().sum::<u32>(), 5_000);
        assert_eq!(types(&read).len(), 21);
        assert_eq!(read.errors[0].messages().count(), 50);

        // With no memory left, an error is still counted under a type.
        let metrics = Metrics::with_limit(1_000);
        for _ in 0..10 {
            let failed = failed_with("TypeError", &"m".repeat(2_000));
            metrics.record_at(NOW, &source(1, "v1"), &[failed]);
        }
        let read = metrics.read(NOW, "shop", 1, 0, None);
        assert_eq!(types(&read).values().sum::<u32>(), total(&read) as u32);
    }

    #[test]
    fn stored_errors_are_added_to_those_counted_since_once() {
        let earlier = Metrics::default();
        let failed = failed_with("TypeError", "boom");
        earlier.record_at(NOW, &source(1, "v1"), std::slice::from_ref(&failed));
        let hour = NOW / HOUR_MS;
        let stored = earlier.hour(NOW, "shop", 1, hour);

        let metrics = Metrics::default();
        metrics.record_at(NOW, &source(1, "v1"), &[failed]);
        assert!(metrics.load_hour(NOW, "shop", 1, hour, &stored));
        let copy = metrics.hour(NOW, "shop", 1, hour);
        let rolled = super::super::ring::roll_up(&copy);
        assert_eq!(
            rolled.errors.types().collect::<Vec<_>>(),
            [("TypeError", 2)]
        );
        let messages: Vec<_> = rolled.errors.messages().collect();
        assert_eq!(messages, [("TypeError", "boom", 2)]);
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);

        // What does not fit is counted, and the hour not stored again.
        let full = Metrics::with_limit(0);
        assert!(!full.load_hour(NOW, "shop", 1, hour, &stored));
        assert!(full.take_hour(NOW, "shop", 1, hour).is_none());
    }

    /// A cell's share of the estimate stays near what its size was chosen for.
    #[test]
    fn a_cell_is_estimated_at_a_couple_of_hundred_bytes() {
        const {
            assert!(CELL_BYTES + 10 * BUCKET_BYTES <= 200);
            assert!(CELL_BYTES + 40 * BUCKET_BYTES <= 400);
        }
    }

    /// One cell in each of the `count` minutes up to [`NOW`].
    fn minutes(count: u64) -> Metrics {
        let metrics = Metrics::default();
        for ago in (0..count).rev() {
            let at = NOW - ago * 60_000;
            metrics.record_at(at, &source(1, "v1"), &[invocation(at)]);
        }
        metrics
    }

    #[test]
    fn a_read_taken_in_pieces_misses_nothing() {
        let metrics = minutes(150);
        let mut pauses = 0;
        let read = metrics.read_between(NOW, "shop", 1, 0, Some("shop"), || pauses += 1);
        assert_eq!((pauses, total(&read)), (2, 150));
        let points = &read.series[&("shop".into(), "v1".into())];
        assert!(points.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn a_read_never_mixes_incarnations() {
        let deleted = |metrics: &Metrics| metrics.remove_at(NOW, "shop", 1);
        let recreated = |metrics: &Metrics| {
            metrics.remove_at(NOW, "shop", 1);
            metrics.record_at(NOW, &source(2, "v2"), &[invocation(NOW)]);
        };
        let superseded = |metrics: &Metrics| {
            metrics.record_at(NOW, &source(2, "v2"), &[invocation(NOW)]);
        };
        let between: [&dyn Fn(&Metrics); 3] = [&deleted, &recreated, &superseded];
        for between in between {
            let metrics = minutes(150);
            let read = metrics.read_between(NOW, "shop", 1, 0, None, || between(&metrics));
            assert!(read.series.is_empty());
        }
    }

    #[test]
    fn a_read_keeps_what_it_copied_before_it_grew_too_old() {
        let metrics = minutes(150);
        let later = NOW + (RETAINED_MINUTES + 1) * 60_000;
        let read = metrics.read_between(NOW, "shop", 1, 0, None, || {
            metrics.dropped_at(later, &source(1, "v1"));
        });
        assert_eq!(total(&read), PIECE_MINUTES as u64);
    }
}
