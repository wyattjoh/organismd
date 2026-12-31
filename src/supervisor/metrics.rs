//! An App's request metrics (ADR 0036), as `GET /apps/{name}/metrics`
//! answers them.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Serialize, Serializer};

use super::{Error, Supervisor, not_found};
use crate::access::{self, Scope};
use crate::log::AppLogs;
use crate::metrics::{Counts, InstanceKey, Metrics, Read, SCALE, Usage};

/// One App's metrics, for a principal that may read them.
pub struct AppMetrics {
    app: String,
    created: u64,
    /// The App's `recordRequests` setting.
    recording: bool,
    metrics: Metrics,
    /// Knows the App's Workers.
    logs: Arc<AppLogs>,
}

/// A range the metrics are read over.
#[derive(Clone, Copy)]
pub struct Range {
    name: &'static str,
    millis: u64,
    step_seconds: u64,
}

impl Range {
    pub fn parse(name: &str) -> Option<Self> {
        (name == "24h").then_some(Self {
            name: "24h",
            millis: 24 * 60 * 60 * 1000,
            step_seconds: 60,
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
    recording: bool,
    histogram: Edges,
    dropped: Dropped,
    series: Vec<Series>,
    /// CPU and memory per Instance; none without a cgroup to sample.
    instances: Vec<InstanceSeries>,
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

/// The names of [`Counts::triggers`] and [`Counts::statuses`], in order.
const TRIGGERS: [&str; 5] = ["http", "service", "queue", "cron", "other"];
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
        triggers: named(&TRIGGERS, &counts.triggers),
        statuses: named(&STATUSES, &counts.statuses),
        duration: Duration {
            zero: counts.duration.zero(),
            buckets: counts.duration.buckets().collect(),
        },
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
    ) -> (Vec<u8>, P) {
        let encode = move || {
            let answer = self.answer(range, worker.as_deref());
            let body = serde_json::to_vec(&answer).expect("an answer is JSON");
            (body, place)
        };
        let body = tokio::task::spawn_blocking(encode).await;
        body.expect("encoding the metrics doesn't panic")
    }

    fn answer(self, range: Range, worker: Option<&str>) -> Answer {
        let end = crate::lease::now_ms();
        let start = end.saturating_sub(range.millis);
        let Read {
            series,
            dropped,
            exporter,
            instances,
        } = self
            .metrics
            .read(end, &self.app, self.created, start, worker);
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
            recording: self.recording,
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
        }
    }
}

impl Supervisor {
    /// App `name`'s metrics, refused to a deploy token whose `scope` doesn't
    /// reach the App.
    pub fn metrics_for(&self, name: &str, scope: Option<&Scope>) -> Result<AppMetrics, Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        Ok(AppMetrics {
            app: name.to_owned(),
            created: entry.created,
            recording: entry.app.record_requests,
            metrics: self.metrics.clone(),
            logs: entry.logs.clone(),
        })
    }
}
