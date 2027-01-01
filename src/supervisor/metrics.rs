//! An App's request metrics (ADR 0036), as `GET /apps/{name}/metrics`
//! answers them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration as Wait;

use anyhow::Context as _;
use serde::{Serialize, Serializer};

use super::{Error, Supervisor, not_found};
use crate::access::{self, Principal};
use crate::log::AppLogs;
use crate::metrics::saver::{Missing, Saver, take_the_fuller};
use crate::metrics::{
    Counts, Errors, HOUR_MS, InstanceKey, Metrics, OTHER, Read, SCALE, Slices, Trigger, Usage,
    roll_up,
};

/// How long reading a long range's objects may take.
const STORED_TIMEOUT: Wait = Wait::from_secs(20);
/// How many types and messages one answer lists; the rest are summed as
/// [`OTHER`]. An hour's are bounded already, but a month has many hours.
const LISTED_ERRORS: usize = 100;

/// One App's metrics, for a principal that may read them.
pub struct AppMetrics {
    app: String,
    created: u64,
    /// The App's `recordRequests` setting.
    recording: bool,
    /// A running Instance of the App has no socket for its spans.
    unrecorded: bool,
    metrics: Metrics,
    /// Reads the days memory no longer holds.
    saver: Saver,
    /// Knows the App's Workers.
    logs: Arc<AppLogs>,
    /// Whether the reader may have error messages.
    messages: bool,
}

/// A range the metrics are read over: a day of minutes, or longer of hours.
#[derive(Clone, Copy)]
pub struct Range {
    name: &'static str,
    millis: u64,
    step_seconds: u64,
}

impl Range {
    pub fn parse(name: &str) -> Option<Self> {
        let (name, hours, step_seconds) = match name {
            "24h" => ("24h", 24, 60),
            "7d" => ("7d", 7 * 24, 3600),
            "30d" => ("30d", 30 * 24, 3600),
            _ => return None,
        };
        Some(Self {
            name,
            millis: hours * HOUR_MS,
            step_seconds,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
    app: String,
    range: &'static str,
    step_seconds: u64,
    start: u64,
    end: u64,
    /// Figures are kept from here to the range's end: time with none counted
    /// was idle.
    since: Option<u64>,
    recording: bool,
    /// Left out unless true: a running Instance isn't recorded, though the
    /// App is to be.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unrecorded: bool,
    /// Left out unless false: stored figures of the range are missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    complete: Option<bool>,
    /// Left out unless true: some of those missing stay missing, rather than
    /// still being loaded.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    left_out: bool,
    histogram: Edges,
    dropped: Dropped,
    series: Vec<Series>,
    /// CPU and memory per Instance; none without a cgroup to sample.
    instances: Vec<InstanceSeries>,
    /// The whole App's, whichever Worker is asked for.
    errors: ErrorList,
}

#[derive(Serialize)]
struct ErrorList {
    types: Vec<TypeCount>,
    /// Left out, not empty, for all but an admin.
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<Vec<MessageCount>>,
}

#[derive(Serialize)]
struct TypeCount {
    #[serde(rename = "type")]
    kind: Box<str>,
    count: u64,
}

#[derive(Serialize)]
struct MessageCount {
    #[serde(rename = "type")]
    kind: Box<str>,
    message: Box<str>,
    count: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceSeries {
    /// The App and the Instance's generation, as the status names it.
    instance: String,
    version: Arc<str>,
    ceiling_mb: u32,
    points: Vec<InstancePoint>,
}

#[derive(Serialize)]
struct InstancePoint {
    t: u64,
    cpu: Figure<f64>,
    memory: Figure<u64>,
}

/// A minute's samples of one figure.
#[derive(Serialize)]
struct Figure<T> {
    mean: T,
    max: T,
}

/// What the histograms' bucket indexes mean.
#[derive(Serialize)]
struct Edges {
    scale: u32,
    unit: &'static str,
}

#[derive(Serialize)]
struct Dropped {
    batches: u64,
    exporter: bool,
}

#[derive(Serialize)]
struct Series {
    worker: Arc<str>,
    version: Arc<str>,
    /// Each made a [`Point`] only as it is encoded, so a body costs no second
    /// copy of its figures.
    #[serde(serialize_with = "points")]
    points: Vec<(u64, Counts)>,
}

#[derive(Serialize)]
struct Point {
    t: u64,
    count: u32,
    errors: u32,
    triggers: BTreeMap<&'static str, u32>,
    statuses: BTreeMap<&'static str, u32>,
    duration: Duration,
}

#[derive(Serialize)]
struct Duration {
    zero: u32,
    buckets: Vec<(i16, u32)>,
}

/// The names of [`Counts::statuses`], in order.
const STATUSES: [&str; 6] = ["1xx", "2xx", "3xx", "4xx", "5xx", "none"];

fn named(names: &[&'static str], counts: &[u32]) -> BTreeMap<&'static str, u32> {
    (names.iter().copied().zip(counts.iter().copied()))
        .filter(|&(_, count)| count > 0)
        .collect()
}

fn points<S: Serializer>(points: &[(u64, Counts)], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(points.iter().map(point))
}

fn point((minute, counts): &(u64, Counts)) -> Point {
    Point {
        t: minute * 60_000,
        count: counts.count,
        errors: counts.errors,
        triggers: named(&Trigger::NAMES, &counts.triggers),
        statuses: named(&STATUSES, &counts.statuses),
        duration: Duration {
            zero: counts.duration.zero(),
            buckets: counts.duration.buckets().collect(),
        },
    }
}

/// The `most` counted of `counts`, the most first, with the rest and `others`
/// summed into one more under `other`, sorted with them.
fn most<K: Ord + Clone>(
    counts: BTreeMap<K, u64>,
    others: u64,
    other: K,
    most: usize,
) -> Vec<(K, u64)> {
    let mut counts: Vec<_> = counts.into_iter().collect();
    // Stable, so ties stay in name order.
    counts.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let rest = counts.split_off(counts.len().min(most));
    let rest = others + rest.iter().map(|&(_, count)| count).sum::<u64>();
    if rest > 0 {
        let at = counts.partition_point(|&(_, count)| count >= rest);
        counts.insert(at, (other, rest));
    }
    counts
}

/// `hours`' errors added up, with their messages when `messages`.
fn error_list(hours: &[Errors], messages: bool) -> ErrorList {
    let (mut types, mut other_types) = (BTreeMap::<&str, u64>::new(), 0);
    let (mut said, mut other_said) = (BTreeMap::<(&str, &str), u64>::new(), 0);
    for errors in hours {
        for (kind, count) in errors.types() {
            match kind {
                OTHER => other_types += u64::from(count),
                _ => *types.entry(kind).or_default() += u64::from(count),
            }
        }
        if messages {
            for (kind, message, count) in errors.messages() {
                *said.entry((kind, message)).or_default() += u64::from(count);
            }
            other_said += u64::from(errors.other_messages());
        }
    }
    let types = most(types, other_types, OTHER, LISTED_ERRORS);
    let said = most(said, other_said, (OTHER, OTHER), LISTED_ERRORS);
    ErrorList {
        types: (types.into_iter())
            .map(|(kind, count)| TypeCount {
                kind: kind.into(),
                count,
            })
            .collect(),
        messages: messages.then(|| {
            (said.into_iter())
                .map(|((kind, message), count)| MessageCount {
                    kind: kind.into(),
                    message: message.into(),
                    count,
                })
                .collect()
        }),
    }
}

fn instance_point((minute, usage): (u64, Usage)) -> InstancePoint {
    let samples = u64::from(usage.samples.max(1));
    let percent = |milli: f64| milli / 1000.0;
    InstancePoint {
        t: minute * 60_000,
        cpu: Figure {
            mean: percent(usage.cpu_sum as f64 / samples as f64),
            max: percent(f64::from(usage.cpu_max)),
        },
        memory: Figure {
            mean: usage.memory_sum / samples,
            max: usage.memory_max,
        },
    }
}

/// The first and last hour, since the Unix epoch, that begin from `start` to
/// `end`.
fn whole_hours(start: u64, end: u64) -> (u64, u64) {
    (start.div_ceil(HOUR_MS), end / HOUR_MS)
}

impl AppMetrics {
    /// Whether `script` is one of the App's Workers.
    pub fn knows(&self, script: &str) -> bool {
        self.logs.knows(script)
    }

    /// The JSON body of the figures over `range` ending now, of `worker` alone
    /// when one is named, made off the async threads, as a full App's takes
    /// long to copy and encode. `place` is what bounds how many are made at
    /// once: it is held until the body is, even if the caller has left, and
    /// handed back with it.
    pub async fn body<P: Send + 'static>(
        self,
        range: Range,
        worker: Option<String>,
        place: P,
    ) -> Result<(Vec<u8>, P), Error> {
        let end = crate::lease::now_ms();
        let start = end.saturating_sub(range.millis);
        // Asked before the figures are read, so that an answer never claims
        // what it was too early for.
        let long = range.step_seconds != 60;
        let mut missing = self
            .saver
            .missing(&self.app, self.created, start / HOUR_MS, long);
        // From the hour before, for a warning of workerd's.
        let stored = match long {
            false => None,
            true => {
                let (hours, newer) = self.stored(start.saturating_sub(HOUR_MS), end).await?;
                missing.left_out |= newer;
                Some(hours)
            }
        };
        let encode = move || {
            let answer = self.answer(range, (start, end), stored, missing, worker.as_deref());
            let body = serde_json::to_vec(&answer).expect("an answer is JSON");
            (body, place)
        };
        let body = tokio::task::spawn_blocking(encode).await;
        Ok(body.expect("encoding the metrics doesn't panic"))
    }

    /// What the daily ring holds of the whole hours from `start` to `end`.
    async fn stored(&self, start: u64, end: u64) -> Result<(Slices, bool), Error> {
        let (first, last) = whole_hours(start, end);
        let read = self
            .saver
            .stored_hours(&self.app, self.created, first, last);
        let read = tokio::time::timeout(STORED_TIMEOUT, read).await;
        (read.context("timed out").and_then(|read| read))
            .with_context(|| format!("read App {}'s stored metrics", self.app))
            .map_err(Error::Internal)
    }

    /// `stored`'s hours, with what memory holds of the last day in place of
    /// whatever of it holds less.
    fn hours(&self, (start, end): (u64, u64), mut stored: Slices) -> Slices {
        let (first, last) = whole_hours(start, end);
        for hour in first.max(last.saturating_sub(24))..=last {
            let minutes = self.metrics.hour(end, &self.app, self.created, hour);
            if !minutes.is_empty() {
                take_the_fuller(&mut stored, hour, roll_up(&minutes));
            }
        }
        stored
    }

    fn answer(
        self,
        range: Range,
        (start, end): (u64, u64),
        stored: Option<Slices>,
        missing: Missing,
        worker: Option<&str>,
    ) -> Answer {
        let Read {
            series,
            dropped,
            exporter,
            instances,
            errors,
            since,
            cut,
        } = match stored {
            None => self
                .metrics
                .read(end, &self.app, self.created, start, worker),
            Some(stored) => {
                let (first, _) = whole_hours(start, end);
                Read::hourly(self.hours((start, end), stored), first, worker)
            }
        };
        // Since it was tracked, or what is kept of it from before that; at
        // whole hours over the ranges that answer in those.
        let sampled = instances.values().filter_map(|points| points.first());
        let kept = (sampled.map(|&(minute, _)| minute))
            .chain(since)
            .chain(self.metrics.since(&self.app, self.created))
            .min();
        // Never before the hours an answer had to leave out.
        let kept = cut.map_or(kept, |cut| kept.map(|kept| kept.max(cut)));
        let since = kept
            .map(|minute| {
                let step = range.step_seconds * 1000;
                (minute.saturating_mul(60_000) / step * step).max(start)
            })
            .filter(|&since| since <= end);
        let instances = (instances.into_iter())
            .map(|(key, points)| {
                let InstanceKey {
                    generation,
                    version,
                    ceiling_mb,
                } = key;
                InstanceSeries {
                    instance: format!("{}.{generation}", self.app),
                    version,
                    ceiling_mb,
                    points: points.into_iter().map(instance_point).collect(),
                }
            })
            .collect();
        Answer {
            app: self.app,
            range: range.name,
            step_seconds: range.step_seconds,
            start,
            end,
            since,
            recording: self.recording,
            unrecorded: self.unrecorded,
            complete: (missing.loading || missing.left_out).then_some(false),
            left_out: missing.left_out,
            histogram: Edges {
                scale: SCALE,
                unit: "us",
            },
            dropped: Dropped {
                batches: dropped,
                exporter,
            },
            series: (series.into_iter())
                .map(|((worker, version), points)| Series {
                    worker,
                    version,
                    points,
                })
                .collect(),
            instances,
            errors: error_list(&errors, self.messages),
        }
    }
}

impl Supervisor {
    /// App `name`'s metrics for `principal`, refused to a deploy token whose
    /// Scope doesn't reach the App.
    pub fn metrics_for(&self, name: &str, principal: &Principal) -> Result<AppMetrics, Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        let scope = principal.scope().map(|scope| &**scope);
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        let unrecorded = entry.app.record_requests
            && (entry.workerd.as_ref())
                .is_some_and(|instance| instance.running() && !instance.recorded);
        Ok(AppMetrics {
            app: name.to_owned(),
            created: entry.created,
            recording: entry.app.record_requests,
            unrecorded,
            metrics: self.metrics.clone(),
            saver: self.saver.clone(),
            logs: entry.logs.clone(),
            messages: principal.reads_error_messages(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_lists_so_many_and_sums_the_rest() {
        let counts = BTreeMap::from([("a", 5), ("b", 9), ("c", 2), ("d", 2)]);
        assert_eq!(
            most(counts.clone(), 0, "other", 2),
            [("b", 9), ("a", 5), ("other", 4)]
        );
        assert_eq!(
            most(counts, 20, "other", 2),
            [("other", 24), ("b", 9), ("a", 5)]
        );
        assert_eq!(most::<&str>(BTreeMap::new(), 0, "other", 2), []);
    }
}
