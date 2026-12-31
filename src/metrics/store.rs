//! What was counted: a cell per App, Worker, Version and minute, for the last
//! 24 hours, within [`LIMIT`] bytes for every App together.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::histogram::{BUCKET_BYTES, Histogram};
use super::{Invocation, Source, Trigger};
use crate::lease::now_ms;

/// The memory every App's metrics may take together, by the estimate below.
const LIMIT: usize = 64 * 1024 * 1024;

/// How many minutes back a cell is kept.
const RETAINED_MINUTES: u64 = 24 * 60;

/// How many Versions of an App are counted apart in one hour; the rest are
/// counted together as [`OTHER`].
const VERSIONS_PER_HOUR: usize = 8;
const OTHER: &str = "other";

/// How many Worker and Version names an App's cells can tell apart at once,
/// as many as an id can name.
const MAX_NAMES: usize = 1 << 16;

/// How many reads are answered at once, each holding a copy of its figures.
const READS_AT_ONCE: usize = 2;

/// The most one hold of the lock copies out for a read: an hour of minutes,
/// or fewer once they have this many cells.
const PIECE_MINUTES: usize = 60;
const PIECE_CELLS: usize = 2048;

/// The longest duration and the oldest end an invocation is taken at.
const MAX_DURATION_US: u64 = 24 * 60 * 60 * 1_000_000;
const MAX_AGE_MS: u64 = 5 * 60 * 1000;
const MAX_AHEAD_MS: u64 = 5 * 1000;

/// How long a deleted App is remembered, so a batch its Instance sent before
/// it was reaped, and decoded late, doesn't count it again.
const DELETED_MINUTES: u64 = 60;

/// The estimate's entry sizes: what each takes beside its own bytes, in map
/// nodes and allocations.
const APP_BYTES: usize = 256;
const MINUTE_BYTES: usize = 128;
const NAME_BYTES: usize = 96;
const HOUR_VERSION_BYTES: usize = 32;
const CELL_OVERHEAD_BYTES: usize = 16;
const CELL_BYTES: usize = size_of::<Cell>() + CELL_OVERHEAD_BYTES;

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
        let trigger = match invocation.trigger {
            Trigger::Http => 0,
            Trigger::Service => 1,
            Trigger::Queue => 2,
            Trigger::Cron => 3,
            Trigger::Other => 4,
        };
        let failed = !invocation.ok || class == 4;
        self.count = self.count.saturating_add(1);
        self.errors = self.errors.saturating_add(u32::from(failed));
        self.triggers[trigger] = self.triggers[trigger].saturating_add(1);
        self.statuses[class] = self.statuses[class].saturating_add(1);
        self.duration.record(duration(invocation));
    }
}

fn duration(invocation: &Invocation) -> u64 {
    invocation.duration_us.min(MAX_DURATION_US)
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
    /// By id, the name and how many refer to it; a free id has none.
    slots: Vec<Option<(Arc<str>, u32)>>,
    ids: BTreeMap<Arc<str>, u16>,
    free: Vec<u16>,
}

impl Names {
    fn len(&self) -> usize {
        self.ids.len()
    }

    fn id(&self, name: &str) -> Option<u16> {
        self.ids.get(name).copied()
    }

    fn name(&self, id: u16) -> &Arc<str> {
        let slot = self.slots[usize::from(id)].as_ref();
        &slot.expect("an id in use has a name").0
    }

    /// The id of `name`, given one if need be: the caller has checked that
    /// fewer than [`MAX_NAMES`] are taken, and [`Names::hold`]s it.
    fn intern(&mut self, name: &str) -> u16 {
        if let Some(id) = self.id(name) {
            return id;
        }
        let id = self.free.pop().unwrap_or_else(|| {
            self.slots.push(None);
            u16::try_from(self.slots.len() - 1).expect("the caller checked for room")
        });
        let name = Arc::<str>::from(name);
        self.slots[usize::from(id)] = Some((name.clone(), 0));
        self.ids.insert(name, id);
        id
    }

    fn hold(&mut self, id: u16) {
        if let Some((_, uses)) = &mut self.slots[usize::from(id)] {
            *uses += 1;
        }
    }

    /// Gives up one reference to `id`, and returns the bytes that freed.
    fn release(&mut self, id: u16) -> usize {
        let slot = &mut self.slots[usize::from(id)];
        if let Some((_, uses)) = slot {
            *uses -= 1;
            if *uses > 0 {
                return 0;
            }
        }
        let Some((name, _)) = slot.take() else {
            return 0;
        };
        self.ids.remove(&name);
        self.free.push(id);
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
    names: Names,
}

impl App {
    fn bytes(&self, name: &str) -> usize {
        APP_BYTES
            + name.len()
            + self.minutes.values().map(Minute::bytes).sum::<usize>()
            + self.versions.values().map(Vec::len).sum::<usize>() * HOUR_VERSION_BYTES
            + self.names.bytes()
    }

    /// Removes the minutes before `oldest`, the hours wholly before it and the
    /// names only they referred to.
    fn expire(&mut self, oldest: u64, bytes: &mut usize) {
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
    }

    /// The minute `at`, made if need be, whatever the limit: there are at
    /// most [`RETAINED_MINUTES`] for each App.
    fn minute(&mut self, at: u64, bytes: &mut usize) -> &mut Minute {
        self.minutes.entry(at).or_insert_with(|| {
            *bytes += MINUTE_BYTES;
            Minute::default()
        })
    }

    /// Counts `invocation` of `worker` in minute `at`, unless it would take
    /// memory past `limit` or names past `max_names`.
    fn count(
        &mut self,
        at: u64,
        worker: &str,
        version: &str,
        invocation: &Invocation,
        bytes: &mut usize,
        (limit, max_names): (usize, usize),
    ) -> bool {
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
        let new_bucket = found
            .unwrap_or(&Histogram::default())
            .grows(duration(invocation));
        let mut cost = usize::from(new_bucket) * BUCKET_BYTES;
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
            return false;
        }
        if cost > 0 && *bytes + cost > limit {
            return false;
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
        minute.cells[index].counts.add(invocation);
        true
    }
}

struct Store {
    apps: BTreeMap<String, App>,
    /// The incarnations deleted lately, and the minute each was.
    deleted: BTreeMap<(String, u64), u64>,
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
            let kept = !app.minutes.is_empty();
            if !kept {
                *bytes -= app.bytes(name);
            }
            kept
        });
        self.deleted.retain(|_, at| *at + DELETED_MINUTES > now);
    }

    /// The incarnation `source` belongs to, unless it was deleted or a later
    /// one has been counted. An earlier one's figures are removed.
    fn app(&mut self, source: &Source) -> Option<(&mut App, &mut usize, (usize, usize))> {
        if self
            .deleted
            .contains_key(&(source.app.clone(), source.created))
        {
            return None;
        }
        let current = self.apps.get(&source.app).map(|app| app.created);
        if current.is_some_and(|created| created > source.created) {
            return None;
        }
        if current != Some(source.created) {
            self.forget(&source.app);
            let app = App {
                created: source.created,
                minutes: BTreeMap::new(),
                versions: BTreeMap::new(),
                names: Names::default(),
            };
            self.bytes += app.bytes(&source.app);
            self.apps.insert(source.app.clone(), app);
        }
        let app = self.apps.get_mut(&source.app)?;
        Some((app, &mut self.bytes, (self.limit, self.max_names)))
    }

    fn forget(&mut self, name: &str) {
        if let Some(app) = self.apps.remove(name) {
            self.bytes -= app.bytes(name);
        }
    }
}

/// A Worker and a Version of it.
type SeriesKey = (Arc<str>, Arc<str>);

/// One incarnation's figures over a range.
#[derive(Default)]
pub struct Read {
    /// By Worker and Version, each minute counted, in order.
    pub series: BTreeMap<SeriesKey, Vec<(u64, Counts)>>,
    pub dropped: u64,
    pub exporter: bool,
}

/// Every App's metrics. Clones share them. Each call holds the lock briefly
/// and never across an await.
#[derive(Clone)]
pub struct Metrics {
    store: Arc<Mutex<Store>>,
    /// A place for each read being answered.
    reads: Arc<Semaphore>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::with_limit(LIMIT)
    }
}

impl Metrics {
    fn with_limit(limit: usize) -> Self {
        Self::with_limits(limit, MAX_NAMES)
    }

    fn with_limits(limit: usize, max_names: usize) -> Self {
        let store = Store {
            apps: BTreeMap::new(),
            deleted: BTreeMap::new(),
            bytes: 0,
            limit,
            max_names,
            expired: 0,
        };
        Self {
            store: Arc::new(Mutex::new(store)),
            reads: Arc::new(Semaphore::new(READS_AT_ONCE)),
        }
    }

    /// Waits for a place to answer a read in, held until the permit is
    /// dropped. Waiting can be given up at any time.
    pub async fn reading(&self) -> OwnedSemaphorePermit {
        let place = self.reads.clone().acquire_owned().await;
        place.expect("the semaphore is never closed")
    }

    fn lock(&self, now_ms: u64) -> MutexGuard<'_, Store> {
        let mut store = self.store.lock().unwrap();
        store.expire(now_ms / 60_000);
        store
    }

    /// Counts a batch's invocations.
    pub fn record(&self, source: &Source, invocations: &[Invocation]) {
        self.record_at(now_ms(), source, invocations);
    }

    fn record_at(&self, now: u64, source: &Source, invocations: &[Invocation]) {
        if invocations.is_empty() {
            return;
        }
        let mut store = self.lock(now);
        let Some((app, bytes, limits)) = store.app(source) else {
            return;
        };
        let mut refused = false;
        for invocation in invocations {
            let Some(worker) = source.workers.get(invocation.worker) else {
                continue;
            };
            // The Instance says when it ended; take that only when it is
            // about now, so no App writes outside the minutes it lived.
            let ended = invocation.ended_ms;
            let recent = ended >= now.saturating_sub(MAX_AGE_MS) && ended <= now + MAX_AHEAD_MS;
            let at = if recent { ended } else { now } / 60_000;
            refused |= !app.count(at, worker, &source.version, invocation, bytes, limits);
        }
        if refused {
            app.minute(now / 60_000, bytes).drop_batch();
        }
    }

    /// A batch organismd received or was offered and did not count.
    pub fn dropped(&self, source: &Source) {
        self.dropped_at(now_ms(), source);
    }

    fn dropped_at(&self, now: u64, source: &Source) {
        if let Some((app, bytes, _)) = self.lock(now).app(source) {
            app.minute(now / 60_000, bytes).drop_batch();
        }
    }

    /// workerd said its own export queue was full, so spans never arrived.
    pub fn exporter_dropped(&self, source: &Source) {
        self.exporter_dropped_at(now_ms(), source);
    }

    fn exporter_dropped_at(&self, now: u64, source: &Source) {
        if let Some((app, bytes, _)) = self.lock(now).app(source) {
            app.minute(now / 60_000, bytes).exporter = true;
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
        store
            .deleted
            .insert((name.to_owned(), created), now / 60_000);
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
        let gone = (name.to_owned(), created);
        let mut read = Read::default();
        let mut piece = Vec::new();
        let mut store = self.lock(now);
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
            let mut more = false;
            for (minutes, (&at, minute)) in app.minutes.range(next..=last).enumerate() {
                if minutes == PIECE_MINUTES || piece.len() >= PIECE_CELLS {
                    (next, more) = (at, true);
                    break;
                }
                read.dropped += u64::from(minute.dropped);
                read.exporter |= minute.exporter;
                for cell in &minute.cells {
                    if wanted.is_some_and(|wanted| wanted != Some(cell.worker)) {
                        continue;
                    }
                    let worker = app.names.name(cell.worker).clone();
                    let version = app.names.name(cell.version).clone();
                    piece.push((at, (worker, version), cell.counts.clone()));
                }
            }
            drop(store);
            for (at, key, counts) in piece.drain(..) {
                read.series.entry(key).or_default().push((at, counts));
            }
            if !more {
                break;
            }
            between();
            store = self.store.lock().unwrap();
        }
        read
    }
}

#[cfg(test)]
mod tests {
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
        let store = metrics.store.lock().unwrap();
        let actual = store.apps.iter().map(|(name, app)| app.bytes(name)).sum();
        (store.bytes, actual)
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
    fn minutes_older_than_a_day_go() {
        let metrics = Metrics::default();
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        metrics.exporter_dropped_at(NOW, &source(1, "v1"));
        let day = RETAINED_MINUTES * 60_000;
        assert_eq!(total(&metrics.read(NOW + day, "shop", 1, 0, None)), 1);
        let gone = metrics.read(NOW + day + 60_000, "shop", 1, 0, None);
        assert_eq!(total(&gone), 0);
        assert!(!gone.exporter);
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
        assert_eq!((recent.dropped, recent.exporter), (1, false));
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

    fn names(metrics: &Metrics) -> (usize, usize) {
        let store = metrics.store.lock().unwrap();
        let names = &store.apps["shop"].names;
        (names.len(), names.slots.len())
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
            assert_eq!(names(&metrics), (10, 10));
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
        assert_eq!(names(&metrics), (3, 3));
        let (estimated, actual) = bytes(&metrics);
        assert_eq!(estimated, actual);
    }

    #[test]
    fn counts_stop_at_the_largest_rather_than_wrap() {
        let metrics = Metrics::default();
        metrics.record_at(NOW, &source(1, "v1"), &[invocation(NOW)]);
        metrics.dropped_at(NOW, &source(1, "v1"));
        let full = {
            let mut store = metrics.store.lock().unwrap();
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

    #[test]
    fn two_reads_are_answered_at_once_and_a_waiter_may_give_up() {
        use futures::FutureExt as _;

        let metrics = Metrics::default();
        let first = metrics.reading().now_or_never().expect("a place");
        let _second = metrics.reading().now_or_never().expect("a place");
        // Polled once, then given up.
        assert!(metrics.reading().now_or_never().is_none());
        drop(first);
        assert!(metrics.reading().now_or_never().is_some());
    }
}
