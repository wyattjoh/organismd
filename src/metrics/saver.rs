//! Stores each App's metrics in its two rings and reads them back (ADR 0036,
//! the objects are [`super::ring`]'s).
//!
//! One saver does it for all Apps. An App's hours are written about every
//! [`INTERVAL`], different Apps' spread over it, and a complete hour is rolled
//! into its day. Nothing is copied until it is about to be written, so a slow
//! or failing bucket holds up no one and piles up nothing: what changed stays
//! marked and is written, as it then is, later.
//!
//! An hour is rewritten whole, so what is stored of it is first loaded into
//! memory, once, and only then may it be replaced. That keeps a restart from
//! losing or doubling what an earlier run stored.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::ring::{self, DAY_SLOTS, HOUR_SLOTS, Slice, Slices, Unit, Unreadable};
use super::store::{MAX_ANSWER_CELLS, complete};
use super::{HOUR_MS, Metrics};
use crate::bucket::Bucket;
use crate::lease::now_ms;

/// How long an App's figures wait to be stored.
pub const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How long the last save of a clean stop may take, for all Apps together.
pub const STOP_BUDGET: Duration = Duration::from_secs(5);
/// How many Apps are loaded or saved at once.
const AT_ONCE: usize = 4;
/// How long one request to the bucket may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
/// The first wait after a failed save; each further one doubles it, up to the
/// interval.
const FIRST_RETRY: Duration = Duration::from_secs(1);
/// Every hourly slot still to be loaded.
const ALL_SLOTS: u32 = (1 << HOUR_SLOTS) - 1;

/// Where the objects are kept: the Organism's bucket, or a test's map.
pub trait Objects: Clone + Send + Sync + 'static {
    /// As [`Bucket::get_bounded`].
    fn get(
        &self,
        path: &Path,
        limit: usize,
    ) -> impl Future<Output = anyhow::Result<Option<Vec<u8>>>> + Send;
    fn put(&self, path: &Path, bytes: Vec<u8>) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn delete_prefix(&self, prefix: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
}

impl Objects for Bucket {
    async fn get(&self, path: &Path, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
        self.get_bounded(path, limit).await
    }

    async fn put(&self, path: &Path, bytes: Vec<u8>) -> anyhow::Result<()> {
        Bucket::put(self, path.as_ref(), bytes).await
    }

    async fn delete_prefix(&self, prefix: &str) -> anyhow::Result<()> {
        Bucket::delete_prefix(self, prefix).await.map(|_| ())
    }
}

/// An App's name and incarnation.
type Key = (String, u64);

/// What the saver knows of one App incarnation's rings.
struct State {
    /// The hourly slots not yet loaded, one bit each.
    unread: u32,
    /// Complete hours still to be written into their days, by hour; at most
    /// an hourly ring's worth.
    folds: Slices,
    /// The hourly slots that hold an object of a newer format, which is never
    /// overwritten, one bit each.
    newer: u32,
    /// Such an object was logged.
    warned: bool,
    failures: u32,
}

struct AppSave {
    /// Held while the App's objects are read and written.
    state: tokio::sync::Mutex<State>,
    /// The App is being deleted: nothing more is written.
    gone: AtomicBool,
    /// What is stored of its hours is in memory.
    loaded: AtomicBool,
    /// Complete hours wait to be written into their days, which until then
    /// lack them.
    folding: AtomicBool,
    /// The latest stored hour that memory lacks some or all of, for good: the
    /// limit refused it, or its object is of a newer format. 0 if none.
    short: AtomicU64,
    /// When it is next saved; `None` while it is.
    due: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct Apps {
    saves: BTreeMap<Key, Arc<AppSave>>,
    deleted: BTreeSet<Key>,
}

struct Inner<O> {
    objects: O,
    metrics: Metrics,
    apps: Mutex<Apps>,
    interval: Duration,
    /// How long one request to the bucket may take, [`ATTEMPT_TIMEOUT`] but
    /// in tests.
    timeout: Duration,
    /// What the schedule's places are counted from.
    began: Instant,
    places: Arc<Semaphore>,
}

/// Clones share everything.
#[derive(Clone)]
pub struct Saver<O = Bucket>(Arc<Inner<O>>);

/// Why an answer can't have all that was stored of its range.
#[derive(Debug, Default, PartialEq)]
pub struct Missing {
    /// Some of it is still to be loaded, or rolled into its day.
    pub loading: bool,
    /// Some of it was left out and stays so: the memory limit or a newer
    /// format kept it out.
    pub left_out: bool,
}

/// Logs, once for an App, that one of its objects is left as it is.
fn warn_newer(state: &mut State, name: &str, path: &Path, format: u8) {
    if !std::mem::replace(&mut state.warned, true) {
        eprintln!(
            "organismd: {path} of App {name}'s metrics is of a newer format ({format}) than this organismd reads, and is left as it is"
        );
    }
}

/// Where in every `interval` App `name` has its turn, so they don't all take it
/// at once: FNV-1a of the name.
pub(crate) fn phase(name: &str, interval: Duration) -> Duration {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let millis = u64::try_from(interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    Duration::from_millis(hash % millis)
}

/// Keeps the newest hours still to be rolled up, so that a bucket that fails
/// for days does not make them pile up.
fn bound(folds: &mut Slices) {
    while folds.len() > HOUR_SLOTS as usize {
        folds.pop_first();
    }
}

/// Runs `work` off the async threads, as a large object takes a while to
/// encode or decode.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let done = tokio::task::spawn_blocking(work).await;
    done.expect("encoding and decoding metrics don't panic")
}

impl<O: Objects> Saver<O> {
    pub fn new(objects: O, metrics: Metrics, interval: Duration) -> Self {
        Self::with_timeout(objects, metrics, interval, ATTEMPT_TIMEOUT)
    }

    fn with_timeout(objects: O, metrics: Metrics, interval: Duration, timeout: Duration) -> Self {
        Self(Arc::new(Inner {
            timeout,
            objects,
            metrics,
            apps: Mutex::default(),
            interval,
            began: Instant::now(),
            places: Arc::new(Semaphore::new(AT_ONCE)),
        }))
    }

    /// Where this saver reads and writes.
    #[cfg(test)]
    pub(crate) fn objects(&self) -> &O {
        &self.0.objects
    }

    /// Notes an App that may have objects stored, to be loaded as soon as
    /// [`Saver::run`] gets to it. Call for every App there is at start, before
    /// its Instance can be counted and saved.
    pub fn register(&self, name: &str, created: u64) {
        let now = Instant::now();
        self.app(name, created, || (ALL_SLOTS, now));
    }

    /// The App's entry, made if need be with the slots to load and when to
    /// save it that `new` says; `None` once it was deleted.
    fn app(
        &self,
        name: &str,
        created: u64,
        new: impl FnOnce() -> (u32, Instant),
    ) -> Option<Arc<AppSave>> {
        let mut apps = self.0.apps.lock().unwrap();
        let key = (name.to_owned(), created);
        if apps.deleted.contains(&key) {
            return None;
        }
        let app = apps.saves.entry(key).or_insert_with(|| {
            let (unread, due) = new();
            Arc::new(AppSave {
                state: tokio::sync::Mutex::new(State {
                    unread,
                    folds: Slices::new(),
                    newer: 0,
                    warned: false,
                    failures: 0,
                }),
                gone: AtomicBool::new(false),
                loaded: AtomicBool::new(unread == 0),
                folding: AtomicBool::new(false),
                short: AtomicU64::new(0),
                due: Mutex::new(Some(due)),
            })
        });
        Some(app.clone())
    }

    /// What an answer from the hour `from` on lacks of what was stored: one of
    /// the minutes in memory, or a `long` one, which reads the days.
    pub fn missing(&self, name: &str, created: u64, from: u64, long: bool) -> Missing {
        let apps = self.0.apps.lock().unwrap();
        let Some(app) = apps.saves.get(&(name.to_owned(), created)) else {
            return Missing::default();
        };
        let folding = long && app.folding.load(Ordering::SeqCst);
        Missing {
            loading: !app.loaded.load(Ordering::SeqCst) || folding,
            // A long range has its hours from the days, which say themselves
            // what they lack. An hourly object's own hour can't be told when
            // it can't be read, so it must not mark a month.
            left_out: !long && app.short.load(Ordering::SeqCst) >= from,
        }
    }

    /// The App's next place in the schedule after now.
    fn next(&self, name: &str) -> Instant {
        let interval = self.0.interval.as_millis().max(1);
        let since = self.0.began.elapsed().as_millis();
        let phase = phase(name, self.0.interval).as_millis();
        let turns = (since + interval - phase) / interval;
        let at = turns * interval + phase;
        self.0.began + Duration::from_millis(u64::try_from(at).unwrap_or(u64::MAX))
    }

    /// Loads and saves until `stop` or `fence` fires.
    pub async fn run(self, stop: CancellationToken, fence: crate::lease::Fence) {
        let pause =
            (self.0.interval / 100).clamp(Duration::from_millis(10), Duration::from_secs(1));
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = fence.cancelled() => return,
                () = tokio::time::sleep(pause) => {}
            }
            self.start_due(now_ms());
        }
    }

    /// Starts the saves that are due, as many as there are places for.
    fn start_due(&self, now: u64) {
        // An App created since the start has nothing to load.
        for (name, created) in self.0.metrics.changed(now) {
            self.app(&name, created, || (0, self.next(&name)));
        }
        let due: Vec<_> = {
            let apps = self.0.apps.lock().unwrap();
            let at = Instant::now();
            let mut due: Vec<_> = (apps.saves.iter())
                .filter_map(|(key, app)| {
                    let due = (*app.due.lock().unwrap())?;
                    (due <= at).then(|| (due, key.clone(), app.clone()))
                })
                .collect();
            due.sort_by_key(|(due, ..)| *due);
            due
        };
        for (_, (name, created), app) in due {
            let Ok(place) = self.0.places.clone().try_acquire_owned() else {
                return;
            };
            *app.due.lock().unwrap() = None;
            let saver = self.clone();
            tokio::spawn(async move {
                let next = match saver.save(&name, created, now_ms(), true).await {
                    Ok(()) => saver.next(&name),
                    Err(retry) => Instant::now() + retry,
                };
                *app.due.lock().unwrap() = Some(next);
                drop(place);
            });
        }
    }

    /// Loads what is stored of the App and writes what changed, as of `now`;
    /// `fold` also writes complete hours into their days. On failure, how long
    /// to wait before the next try.
    async fn save(&self, name: &str, created: u64, now: u64, fold: bool) -> Result<(), Duration> {
        let Some(app) = self.app(name, created, || (0, self.next(name))) else {
            return Ok(());
        };
        let mut state = app.state.lock().await;
        let saved = async {
            self.load(name, created, now, &app, &mut state).await?;
            app.loaded.store(true, Ordering::SeqCst);
            // First, as an hour about to be written may take the slot of one
            // still only there. A failure is left to the second pass.
            if fold {
                let _ = self.fold(name, created, now, &app, &mut state).await;
            }
            self.save_hours(name, created, now, &app, &mut state)
                .await?;
            if fold {
                self.fold(name, created, now, &app, &mut state).await?;
            }
            anyhow::Ok(())
        };
        match saved.await {
            Ok(()) => {
                state.failures = 0;
                Ok(())
            }
            Err(error) => {
                state.failures = state.failures.saturating_add(1);
                if state.failures.is_power_of_two() {
                    eprintln!(
                        "organismd: could not save App {name}'s metrics; retrying: {error:#}"
                    );
                }
                let doubled = FIRST_RETRY.saturating_mul(1 << (state.failures - 1).min(16));
                Err(doubled.min(self.0.interval))
            }
        }
    }

    async fn get(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        let get = self.0.objects.get(path, ring::MAX_STORED_BYTES);
        let got = tokio::time::timeout(self.0.timeout, get).await;
        got.context("timed out")?
            .with_context(|| format!("read {path}"))
    }

    async fn put(&self, path: &Path, bytes: Vec<u8>) -> anyhow::Result<()> {
        let put = self.0.objects.put(path, bytes);
        let written = tokio::time::timeout(self.0.timeout, put).await;
        written
            .context("timed out")?
            .with_context(|| format!("write {path}"))
    }

    /// Loads every hourly slot not yet loaded, the newest first, into memory,
    /// each once. Complete hours are also to be rolled into their days, which
    /// an earlier run may not have done.
    async fn load(
        &self,
        name: &str,
        created: u64,
        now: u64,
        app: &AppSave,
        state: &mut State,
    ) -> anyhow::Result<()> {
        let current = now / HOUR_MS;
        for back in 0..HOUR_SLOTS {
            let hour = current.saturating_sub(back);
            let slot = 1 << (hour % HOUR_SLOTS);
            if state.unread & slot == 0 || app.gone.load(Ordering::SeqCst) {
                continue;
            }
            let path = ring::hour_path(name, hour);
            if let Some(bytes) = self.get(&path).await? {
                match blocking(move || ring::decode(Unit::Hour, &bytes)).await {
                    // The clock was set back. The slot stays unread, so that
                    // what it holds is not written over, and is loaded once
                    // its hour comes. One more than a ring ahead is nonsense.
                    Ok(stored)
                        if stored.created == created
                            && stored.at > current + 1
                            && stored.at <= current + HOUR_SLOTS =>
                    {
                        continue;
                    }
                    Ok(stored)
                        if stored.created == created
                            && stored.at % HOUR_SLOTS == hour % HOUR_SLOTS
                            && stored.at <= current + 1 =>
                    {
                        let metrics = &self.0.metrics;
                        // Since when figures are kept, as the object says
                        // or shows.
                        let first = stored.slices.keys().next().copied();
                        if let Some(minute) = stored.since.into_iter().chain(first).min() {
                            metrics.keep_since(name, created, minute);
                        }
                        let whole =
                            metrics.load_hour(now, name, created, stored.at, &stored.slices);
                        if !whole {
                            app.short.fetch_max(stored.at, Ordering::SeqCst);
                        }
                        // One loaded in part is never copied again, so what
                        // is stored of it goes to its day from here.
                        if (complete(stored.at, now) || !whole) && !stored.slices.is_empty() {
                            let rolled = ring::roll_up(&stored.slices);
                            state.folds.insert(stored.at, rolled);
                            app.folding.store(true, Ordering::SeqCst);
                        }
                    }
                    // Never written over, and the other hours go on.
                    Err(Unreadable::Newer(format)) => {
                        state.newer |= slot;
                        app.short.fetch_max(hour, Ordering::SeqCst);
                        warn_newer(state, name, &path, format);
                    }
                    // Another App's, another hour's or damaged: overwritten
                    // when its slot's turn comes.
                    Ok(_) | Err(Unreadable::Invalid) => {}
                }
            }
            state.unread &= !slot;
        }
        Ok(())
    }

    /// Writes the hours that changed, one copy at a time.
    async fn save_hours(
        &self,
        name: &str,
        created: u64,
        now: u64,
        app: &AppSave,
        state: &mut State,
    ) -> anyhow::Result<()> {
        let metrics = &self.0.metrics;
        for hour in metrics.due_hours(now, name, created) {
            if app.gone.load(Ordering::SeqCst) {
                return Ok(());
            }
            if state.unread & (1 << (hour % HOUR_SLOTS)) != 0 {
                continue;
            }
            let Some((slices, changed)) = metrics.take_hour(now, name, created, hour) else {
                continue;
            };
            let rolled = complete(hour, now).then(|| ring::roll_up(&slices));
            if changed && state.newer & (1 << (hour % HOUR_SLOTS)) == 0 {
                let since = metrics.since(name, created);
                let object =
                    blocking(move || ring::encode(Unit::Hour, hour, created, since, &slices)).await;
                if let Err(error) = self.put(&ring::hour_path(name, hour), object).await {
                    metrics.keep_hour(name, created, hour);
                    return Err(error);
                }
            }
            if let Some(rolled) = rolled {
                state.folds.insert(hour, rolled);
                app.folding.store(true, Ordering::SeqCst);
                bound(&mut state.folds);
            }
        }
        Ok(())
    }

    /// Writes the complete hours into their days, replacing what a day holds
    /// of each, so doing it again changes nothing.
    async fn fold(
        &self,
        name: &str,
        created: u64,
        now: u64,
        app: &AppSave,
        state: &mut State,
    ) -> anyhow::Result<()> {
        let today = now / HOUR_MS / 24;
        state.folds.retain(|hour, _| hour / 24 + DAY_SLOTS > today);
        while let Some((&first, _)) = state.folds.first_key_value() {
            if app.gone.load(Ordering::SeqCst) {
                return Ok(());
            }
            let day = first / 24;
            let path = ring::day_path(name, day);
            let hours = day * 24..(day + 1) * 24;
            let mut stored = None;
            if let Some(bytes) = self.get(&path).await? {
                match blocking(move || ring::decode(Unit::Day, &bytes)).await {
                    // Another day of the slot is an earlier one, or this
                    // clock or the one that made it is far off.
                    Ok(held) if held.created == created && held.at == day => stored = Some(held),
                    // Never written over: the day goes without these hours.
                    Err(Unreadable::Newer(format)) => {
                        warn_newer(state, name, &path, format);
                        state.folds.retain(|hour, _| !hours.contains(hour));
                        continue;
                    }
                    Ok(_) | Err(Unreadable::Invalid) => {}
                }
            }
            let before = stored.map(|held| held.slices);
            let mut slices = before.clone().unwrap_or_default();
            let folded = state.folds.range(hours.clone());
            slices.extend(folded.map(|(&hour, slice)| (hour, slice.clone())));
            if before.as_ref() != Some(&slices) {
                let since = self.0.metrics.since(name, created);
                let object =
                    blocking(move || ring::encode(Unit::Day, day, created, since, &slices)).await;
                self.put(&path, object).await?;
            }
            state.folds.retain(|hour, _| !hours.contains(hour));
        }
        app.folding.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Writes what changed of every App, for a clean stop, within `budget`.
    /// Days are left to the next start, which rolls the stored hours into them.
    pub async fn save_all(&self, budget: Duration) {
        self.save_all_at(now_ms(), budget).await;
    }

    async fn save_all_at(&self, now: u64, budget: Duration) {
        let mut apps: BTreeSet<Key> = self.0.metrics.changed(now).into_iter().collect();
        // A save under way has already taken what it writes, which the process
        // must not end before; what it fails to write is written here.
        {
            let under_way = self.0.apps.lock().unwrap();
            let busy =
                (under_way.saves.iter()).filter(|(_, app)| app.due.lock().unwrap().is_none());
            apps.extend(busy.map(|(key, _)| key.clone()));
        }
        let saves = futures::stream::iter(apps)
            .map(|(name, created)| async move { self.save(&name, created, now, false).await })
            .buffer_unordered(AT_ONCE)
            .collect::<Vec<_>>();
        match tokio::time::timeout(budget, saves).await {
            Ok(saved) if saved.iter().all(Result::is_ok) => {}
            _ => eprintln!("organismd: stopping before all metrics were saved"),
        }
    }

    /// Deletes both rings of App `name`, whose incarnation `created` was
    /// deleted, after any write of it under way, and writes none again.
    pub async fn delete(&self, name: &str, created: u64) -> anyhow::Result<()> {
        let key = (name.to_owned(), created);
        let app = {
            let mut apps = self.0.apps.lock().unwrap();
            apps.deleted.insert(key.clone());
            apps.saves.get(&key).cloned()
        };
        if let Some(app) = app {
            app.gone.store(true, Ordering::SeqCst);
            drop(app.state.lock().await);
            self.0.apps.lock().unwrap().saves.remove(&key);
        }
        let prefix = ring::prefix(name);
        self.0.objects.delete_prefix(&prefix).await
    }

    /// What the daily ring holds of the hours `first..=last`, by hour, the
    /// newest days first until [`MAX_ANSWER_CELLS`], and whether one of the
    /// days read is of a newer format, so left out.
    pub async fn stored_hours(
        &self,
        name: &str,
        created: u64,
        first: u64,
        last: u64,
    ) -> anyhow::Result<(Slices, bool)> {
        let days = (first / 24..=last / 24).rev().take(DAY_SLOTS as usize);
        let mut objects = futures::stream::iter(days)
            .map(|day| async move {
                let stored = self.get(&ring::day_path(name, day)).await?;
                anyhow::Ok((day, stored))
            })
            .buffered(AT_ONCE);
        let mut hours = Slices::new();
        let mut cells = 0;
        let mut newer = false;
        while let Some((day, stored)) = objects.try_next().await? {
            let Some(bytes) = stored else {
                continue;
            };
            let stored = match blocking(move || ring::decode(Unit::Day, &bytes)).await {
                Ok(stored) => stored,
                Err(Unreadable::Newer(_)) => {
                    newer = true;
                    continue;
                }
                Err(Unreadable::Invalid) => continue,
            };
            if stored.created != created || stored.at != day {
                continue;
            }
            for (hour, slice) in stored.slices {
                if (first..=last).contains(&hour) {
                    cells += slice.cells.len();
                    hours.insert(hour, slice);
                }
            }
            if cells > MAX_ANSWER_CELLS {
                break;
            }
        }
        Ok((hours, newer))
    }
}

/// Adds to `hours` what `counted` holds, keeping of each hour whichever holds
/// more: memory has what was counted since the last save, and the ring what
/// memory no longer has whole.
pub fn take_the_fuller(hours: &mut Slices, hour: u64, counted: Slice) {
    let held = hours.entry(hour).or_default();
    if counted.weight() > held.weight() || *held == Slice::default() {
        *held = counted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{Invocation, Source, Trigger};

    /// A bucket of a map, which can be made to fail or to hang.
    #[derive(Clone, Default)]
    struct Memory {
        objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        failing: Arc<AtomicBool>,
        hanging: Arc<AtomicBool>,
        /// Writes of days fail.
        no_days: Arc<AtomicBool>,
        /// A put waits here while it is held.
        gate: Arc<tokio::sync::Mutex<()>>,
        /// The ring of each write, in order.
        written: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Memory {
        async fn answer(&self) -> anyhow::Result<()> {
            if self.hanging.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            anyhow::ensure!(!self.failing.load(Ordering::SeqCst), "the store fails");
            Ok(())
        }

        fn writes(&self) -> Vec<&'static str> {
            self.written.lock().unwrap().clone()
        }

        fn keys(&self, part: &str) -> Vec<String> {
            let objects = self.objects.lock().unwrap();
            let keys = objects.keys().filter(|key| key.contains(part));
            keys.cloned().collect()
        }
    }

    impl Objects for Memory {
        async fn get(&self, path: &Path, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
            self.answer().await?;
            let stored = self.objects.lock().unwrap().get(path.as_ref()).cloned();
            assert!(stored.as_ref().is_none_or(|bytes| bytes.len() <= limit));
            Ok(stored)
        }

        async fn put(&self, path: &Path, bytes: Vec<u8>) -> anyhow::Result<()> {
            self.answer().await?;
            let _through = self.gate.lock().await;
            let day = path.as_ref().contains("/day-");
            let refused = day && self.no_days.load(Ordering::SeqCst);
            anyhow::ensure!(!refused, "the store takes no days");
            let ring = if day { "day" } else { "hour" };
            self.written.lock().unwrap().push(ring);
            let mut objects = self.objects.lock().unwrap();
            objects.insert(path.as_ref().to_owned(), bytes);
            Ok(())
        }

        async fn delete_prefix(&self, prefix: &str) -> anyhow::Result<()> {
            self.answer().await?;
            let prefix = format!("{prefix}/");
            let mut objects = self.objects.lock().unwrap();
            objects.retain(|key, _| !key.starts_with(&prefix));
            Ok(())
        }
    }

    /// Ten minutes into an hour, late enough that months fit before it.
    const HOUR: u64 = 500_000;
    const NOW: u64 = HOUR * HOUR_MS + 10 * 60_000;

    /// One run of organismd: its memory and its saver.
    struct Run {
        metrics: Metrics,
        saver: Saver<Memory>,
    }

    impl Run {
        fn new(memory: &Memory) -> Self {
            let metrics = Metrics::default();
            let saver = Saver::new(memory.clone(), metrics.clone(), INTERVAL);
            Self { metrics, saver }
        }

        /// A run that finds App `shop` there at its start.
        fn restarted(memory: &Memory) -> Self {
            let run = Self::new(memory);
            run.saver.register("shop", 1);
            run
        }

        fn count(&self, now: u64, requests: usize) {
            let source = Source {
                app: "shop".into(),
                created: 1,
                generation: 1,
                version: "v1".into(),
                workers: vec!["shop".into()],
            };
            let invocations: Vec<_> = (0..requests)
                .map(|_| Invocation {
                    worker: 0,
                    trigger: Trigger::Http,
                    status: Some(200),
                    ok: true,
                    ended_ms: now,
                    duration_us: 1500,
                    error: None,
                })
                .collect();
            self.metrics.record_at(now, &source, &invocations);
        }

        async fn save(&self, now: u64) -> bool {
            self.saver.save("shop", 1, now, true).await.is_ok()
        }

        /// What memory counted from `since` on.
        fn counted(&self, now: u64, since: u64) -> u64 {
            let read = self.metrics.read(now, "shop", 1, since, None);
            let points = read.series.values().flatten();
            points.map(|(_, counts)| u64::from(counts.count)).sum()
        }

        /// What the daily ring holds of the hours `first..=last`.
        async fn in_days(&self, first: u64, last: u64) -> u64 {
            let hours = self.saver.stored_hours("shop", 1, first, last).await;
            hours.unwrap().0.values().map(Slice::weight).sum()
        }
    }

    #[tokio::test]
    async fn the_rings_never_hold_more_than_their_slots() {
        let memory = Memory::default();
        let run = Run::new(&memory);
        for hour in HOUR..HOUR + 40 * 24 {
            let now = hour * HOUR_MS + 30 * 60_000;
            run.count(now, 1);
            assert!(run.save(now).await);
            assert!(run.save(now + 40 * 60_000).await);
            assert!(memory.keys("/hour-").len() <= HOUR_SLOTS as usize);
            assert!(memory.keys("/day-").len() <= DAY_SLOTS as usize);
        }
        assert_eq!(memory.keys("/hour-").len(), HOUR_SLOTS as usize);
        assert_eq!(memory.keys("/day-").len(), DAY_SLOTS as usize);
        let last = HOUR + 40 * 24 - 1;
        assert_eq!(run.in_days(last - 7 * 24 + 1, last).await, 7 * 24);
        // The oldest slot's day is the one a month back; no earlier one shows.
        let held = run.in_days(last - 30 * 24, last).await;
        assert!((30 * 24 - 23..=30 * 24 + 1).contains(&held), "{held}");
    }

    #[tokio::test]
    async fn a_restart_within_an_hour_loses_and_doubles_nothing() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);

        let second = Run::restarted(&memory);
        // Counted before anything was loaded.
        second.count(NOW + 1000, 2);
        assert!(second.save(NOW + 2000).await);
        assert_eq!(second.counted(NOW + 2000, 0), 5);
        assert!(second.save(NOW + 3000).await);
        assert_eq!(second.counted(NOW + 3000, 0), 5);

        // Past the hour, its day holds it once, however often it restarts.
        let later = NOW + HOUR_MS;
        for _ in 0..2 {
            let run = Run::restarted(&memory);
            assert!(run.save(later).await);
            assert_eq!(run.counted(later, 0), 5);
            assert_eq!(run.in_days(HOUR, HOUR).await, 5);
        }
    }

    #[tokio::test]
    async fn samples_survive_restarts_with_one_generations_entries_apart() {
        let memory = Memory::default();
        let sample = |run: &Run, now: u64, ceiling_mb: u64| {
            let source = Source {
                app: "shop".into(),
                created: 1,
                generation: 4,
                version: "v1".into(),
                workers: vec!["shop".into()],
            };
            run.metrics.sample_at(now, &source, ceiling_mb, 1000, 50);
        };
        let first = Run::new(&memory);
        sample(&first, NOW, 128);
        sample(&first, NOW, 256);
        assert!(first.save(NOW).await);

        let second = Run::restarted(&memory);
        sample(&second, NOW + 60_000, 256);
        assert!(second.save(NOW + 60_000).await);
        let read = second.metrics.read(NOW + 60_000, "shop", 1, 0, None);
        let samples: Vec<_> = (read.instances.iter())
            .map(|(key, points)| (key.ceiling_mb, points.len()))
            .collect();
        assert_eq!(samples, [(128, 1), (256, 2)]);

        // Its day holds the sums of the hour.
        assert!(second.save(NOW + HOUR_MS).await);
        let hours = second.saver.stored_hours("shop", 1, HOUR, HOUR).await;
        let usage: Vec<_> = (hours.unwrap().0[&HOUR].instances.values())
            .map(|usage| (usage.samples, usage.cpu_sum, usage.memory_sum))
            .collect();
        assert_eq!(usage, [(1, 1000, 50), (2, 2000, 100)]);
    }

    #[tokio::test]
    async fn an_hour_left_in_the_ring_reaches_its_day_after_a_long_stop() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        first.saver.save_all_at(NOW, STOP_BUDGET).await;
        assert_eq!(memory.keys("/day-"), Vec::<String>::new());

        let later = NOW + 40 * HOUR_MS;
        let second = Run::restarted(&memory);
        assert!(second.save(later).await);
        assert_eq!(second.counted(later, 0), 0);
        assert_eq!(second.in_days(HOUR, HOUR).await, 3);
    }

    #[tokio::test]
    async fn another_incarnations_objects_are_ignored() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW + HOUR_MS).await);
        let second = Run::new(&memory);
        second.saver.register("shop", 2);
        assert!(
            second
                .saver
                .save("shop", 2, NOW + HOUR_MS, true)
                .await
                .is_ok()
        );
        let read = second.metrics.read(NOW + HOUR_MS, "shop", 2, 0, None);
        assert!(read.series.is_empty());
        let hours = second.saver.stored_hours("shop", 2, HOUR, HOUR).await;
        assert!(hours.unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn a_newer_format_is_never_overwritten_and_costs_only_what_it_holds() {
        for slot in ["hour", "day"] {
            let memory = Memory::default();
            let first = Run::new(&memory);
            first.count(NOW, 3);
            assert!(first.save(NOW + HOUR_MS).await);
            let key = memory.keys(&format!("/{slot}-")).remove(0);
            memory.objects.lock().unwrap().get_mut(&key).unwrap()[4] = 9;
            let before = memory.objects.lock().unwrap()[&key].clone();

            let later = NOW + 2 * HOUR_MS;
            let second = Run::restarted(&memory);
            second.count(NOW + HOUR_MS, 1);
            assert!(second.save(NOW + HOUR_MS + 1).await);
            assert!(second.save(later).await);
            assert_eq!(memory.objects.lock().unwrap()[&key], before, "{slot}");

            // The other hour is stored, and into the same day, which holds
            // the first already, unless that is the newer one.
            let next = Run::restarted(&memory);
            assert!(next.save(later).await);
            assert_eq!(next.counted(later, NOW + HOUR_MS / 2), 1, "{slot}");
            let (hours, newer) = (next.saver)
                .stored_hours("shop", 1, HOUR, HOUR + 1)
                .await
                .unwrap();
            assert_eq!(newer, slot == "day");
            let stored: u64 = hours.values().map(Slice::weight).sum();
            assert_eq!(stored, if slot == "day" { 0 } else { 4 }, "{slot}");

            // Only the minutes lack a newer hour, and only if they hold it: the
            // days of a long range don't, and a day is known once read.
            for long in [false, true] {
                let missing = |from| next.saver.missing("shop", 1, from, long);
                assert!(!missing(HOUR).loading, "{slot}");
                assert_eq!(missing(HOUR).left_out, slot == "hour" && !long);
                assert!(!missing(HOUR + 1).left_out);
            }
        }
    }

    #[tokio::test]
    async fn a_long_range_is_loading_until_its_hours_are_in_their_days() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);

        memory.no_days.store(true, Ordering::SeqCst);
        let run = Run::restarted(&memory);
        assert!(!run.save(NOW + HOUR_MS).await);
        assert!(run.saver.missing("shop", 1, HOUR, true).loading);
        assert!(!run.saver.missing("shop", 1, HOUR, false).loading);
        memory.no_days.store(false, Ordering::SeqCst);
        assert!(run.save(NOW + HOUR_MS).await);
        assert_eq!(run.saver.missing("shop", 1, HOUR, true), Missing::default());
        assert_eq!(run.in_days(HOUR, HOUR).await, 3);
    }

    #[tokio::test]
    async fn since_when_figures_are_kept_survives_restarts() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        // Tracked, and nothing counted.
        first.metrics.track_at(NOW, "shop", 1);
        assert!(first.save(NOW).await);

        // Even after longer than memory keeps.
        for later in [NOW + 3 * HOUR_MS, NOW + 60 * HOUR_MS] {
            let run = Run::restarted(&memory);
            run.metrics.track_at(later, "shop", 1);
            assert_eq!(run.metrics.since("shop", 1), Some(later / 60_000));
            assert!(run.save(later).await);
            assert_eq!(run.metrics.since("shop", 1), Some(NOW / 60_000));
        }
    }

    #[tokio::test]
    async fn an_app_is_loaded_once_its_stored_hours_are_in_memory() {
        let memory = Memory::default();
        memory.failing.store(true, Ordering::SeqCst);
        let run = Run::restarted(&memory);
        let loading = || run.saver.missing("shop", 1, HOUR, false).loading;
        assert!(loading());
        assert!(!run.save(NOW).await);
        assert!(loading());
        memory.failing.store(false, Ordering::SeqCst);
        assert!(run.save(NOW).await);
        assert!(!loading());
        // One created since the start has nothing to load.
        let other = run.saver.missing("other", 2, HOUR, true);
        assert_eq!(other, Missing::default());
    }

    #[tokio::test]
    async fn hours_the_limit_kept_out_of_memory_are_left_out_of_it_alone() {
        let memory = Memory::default();
        let before = Run::new(&memory);
        before.count(NOW, 3);
        assert!(before.save(NOW).await);

        let metrics = Metrics::with_limit(0);
        let saver = Saver::new(memory.clone(), metrics, INTERVAL);
        saver.register("shop", 1);
        assert!(saver.save("shop", 1, NOW, true).await.is_ok());
        let missing = |from, long| saver.missing("shop", 1, from, long);
        let left_out = Missing {
            loading: false,
            left_out: true,
        };
        assert_eq!(missing(HOUR, false), left_out);
        assert_eq!(missing(HOUR + 1, false), Missing::default());
        // A long range has the hour from its day.
        assert_eq!(missing(HOUR, true), Missing::default());
    }

    #[tokio::test]
    async fn a_day_of_a_clock_far_ahead_is_written_over() {
        let memory = Memory::default();
        let ahead = Run::new(&memory);
        let later = NOW + DAY_SLOTS * 24 * HOUR_MS;
        ahead.count(later, 1);
        assert!(ahead.save(later + HOUR_MS).await);
        assert_eq!(memory.keys("/day-").len(), 1);

        let run = Run::new(&memory);
        run.count(NOW, 3);
        assert!(run.save(NOW + HOUR_MS).await);
        assert_eq!(run.in_days(HOUR, HOUR).await, 3);
    }

    #[tokio::test]
    async fn a_failed_save_catches_up() {
        let memory = Memory::default();
        let run = Run::restarted(&memory);
        run.count(NOW, 3);
        memory.failing.store(true, Ordering::SeqCst);
        assert!(!run.save(NOW).await);
        run.count(NOW + 1, 1);
        assert!(!run.save(NOW + HOUR_MS).await);
        memory.failing.store(false, Ordering::SeqCst);
        assert!(run.save(NOW + HOUR_MS).await);
        assert_eq!(run.in_days(HOUR, HOUR).await, 4);
        let next = Run::restarted(&memory);
        assert!(next.save(NOW + HOUR_MS).await);
        assert_eq!(next.counted(NOW + HOUR_MS, 0), 4);
    }

    #[tokio::test]
    async fn nothing_is_replaced_before_it_is_loaded() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);
        let stored = memory.objects.lock().unwrap().clone();
        let second = Run::restarted(&memory);
        second.count(NOW, 1);
        memory.failing.store(true, Ordering::SeqCst);
        second.saver.save_all_at(NOW, Duration::from_secs(1)).await;
        assert_eq!(*memory.objects.lock().unwrap(), stored);
    }

    #[tokio::test]
    async fn a_hanging_store_delays_no_counting_and_each_try_ends() {
        let memory = Memory::default();
        let mut run = Run::new(&memory);
        let timeout = Duration::from_secs(1);
        run.saver = Saver::with_timeout(memory.clone(), run.metrics.clone(), INTERVAL, timeout);
        run.count(NOW, 1);
        memory.hanging.store(true, Ordering::SeqCst);
        let saver = run.saver.clone();
        let save = tokio::spawn(async move { saver.save("shop", 1, NOW, true).await });
        tokio::task::yield_now().await;
        run.count(NOW, 1);
        assert_eq!(run.counted(NOW, 0), 2);
        assert!(save.await.unwrap().is_err());
        let began = Instant::now();
        run.saver.save_all_at(NOW, Duration::from_millis(100)).await;
        assert!(began.elapsed() < timeout, "{:?}", began.elapsed());
    }

    #[tokio::test]
    async fn a_delete_takes_both_rings_and_no_late_save_brings_one_back() {
        let memory = Memory::default();
        let run = Run::new(&memory);
        run.count(NOW, 1);
        assert!(run.save(NOW + HOUR_MS).await);
        assert!(!memory.keys("/hour-").is_empty() && !memory.keys("/day-").is_empty());

        run.count(NOW + HOUR_MS, 1);
        let held = memory.gate.clone().lock_owned().await;
        let saver = run.saver.clone();
        let save = tokio::spawn(async move { saver.save("shop", 1, NOW + HOUR_MS, true).await });
        tokio::task::yield_now().await;
        let saver = run.saver.clone();
        let delete = tokio::spawn(async move { saver.delete("shop", 1).await });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!delete.is_finished(), "a delete passed a write under way");
        drop(held);
        delete.await.unwrap().unwrap();
        save.await.unwrap().unwrap();
        assert_eq!(memory.keys("shop"), Vec::<String>::new());
        run.count(NOW + HOUR_MS, 1);
        assert!(run.save(NOW + 2 * HOUR_MS).await);
        assert_eq!(memory.keys("shop"), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_clean_stop_waits_for_a_save_under_way() {
        let memory = Memory::default();
        let run = Run::new(&memory);
        // At the real time, which the schedule goes by.
        let now = now_ms();
        run.count(now, 1);
        let held = memory.gate.clone().lock_owned().await;
        run.saver.app("shop", 1, || (0, Instant::now()));
        run.saver.start_due(now);
        // The save has taken what it writes once the metrics list nothing.
        while !run.metrics.changed(now).is_empty() {
            tokio::task::yield_now().await;
        }
        let saver = run.saver.clone();
        let stop = tokio::spawn(async move { saver.save_all_at(now, STOP_BUDGET).await });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!stop.is_finished(), "a stop passed a write under way");
        drop(held);
        stop.await.unwrap();
        assert_eq!(memory.keys("/hour-").len(), 1);
    }

    #[tokio::test]
    async fn a_clock_set_back_writes_over_nothing_newer() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);

        let second = Run::restarted(&memory);
        let earlier = NOW - 3 * HOUR_MS;
        second.count(earlier, 1);
        assert!(second.save(earlier).await);
        // The clock is right again.
        second.count(NOW, 2);
        assert!(second.save(NOW).await);
        let next = Run::restarted(&memory);
        assert!(next.save(NOW).await);
        assert_eq!(next.counted(NOW, 0), 6);
    }

    #[tokio::test]
    async fn an_hour_reaches_its_day_before_its_slot_is_taken() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);

        let later = NOW + HOUR_SLOTS * HOUR_MS;
        let second = Run::restarted(&memory);
        second.count(later, 1);
        assert!(second.save(later).await);
        assert_eq!(second.in_days(HOUR, HOUR).await, 3);
        // A process that died between the two writes lost nothing.
        assert_eq!(memory.writes()[1..], ["day", "hour"]);
    }

    #[tokio::test]
    async fn an_hour_too_large_to_load_still_reaches_its_day() {
        let memory = Memory::default();
        let first = Run::new(&memory);
        first.count(NOW, 3);
        assert!(first.save(NOW).await);

        let metrics = Metrics::with_limit(0);
        let saver = Saver::new(memory.clone(), metrics.clone(), INTERVAL);
        let second = Run { metrics, saver };
        second.saver.register("shop", 1);
        assert!(second.save(NOW).await);
        assert!(second.save(NOW + HOUR_SLOTS * HOUR_MS).await);
        assert_eq!(second.in_days(HOUR, HOUR).await, 3);
    }

    #[tokio::test]
    async fn a_failed_delete_can_be_tried_again() {
        let memory = Memory::default();
        let run = Run::new(&memory);
        run.count(NOW, 1);
        assert!(run.save(NOW).await);
        memory.failing.store(true, Ordering::SeqCst);
        assert!(run.saver.delete("shop", 1).await.is_err());
        memory.failing.store(false, Ordering::SeqCst);
        run.saver.delete("shop", 1).await.unwrap();
        assert_eq!(memory.keys("shop"), Vec::<String>::new());
    }

    #[test]
    fn apps_are_spread_over_the_interval() {
        let phases: BTreeSet<_> = (0..30)
            .map(|app| phase(&format!("app-{app}"), INTERVAL).as_secs() / 30)
            .collect();
        assert!(phases.len() >= 7, "{phases:?}");
    }
}
