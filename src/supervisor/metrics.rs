//! An App's request metrics (ADR 0036), as `GET /apps/{name}/metrics`
//! answers them.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;

use super::{Error, Supervisor, not_found};
use crate::access::{self, Scope};
use crate::log::AppLogs;
use crate::metrics::{Counts, Metrics, Read, SCALE};

/// One App's metrics, for a principal that may read them.
pub struct AppMetrics {
    app: String,
    created: u64,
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
    /// CPU and memory per Instance, which organismd doesn't keep yet.
    instances: [(); 0],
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
    worker: String,
    version: String,
    points: Vec<Point>,
}

#[derive(Serialize)]
struct Point {
    t: u64,
    count: u64,
    errors: u64,
    triggers: BTreeMap<&'static str, u64>,
    statuses: BTreeMap<&'static str, u64>,
    duration: Duration,
}

#[derive(Serialize)]
struct Duration {
    zero: u64,
    buckets: Vec<(i16, u64)>,
}

/// The names of [`Counts::triggers`] and [`Counts::statuses`], in order.
const TRIGGERS: [&str; 5] = ["http", "service", "queue", "cron", "other"];
const STATUSES: [&str; 6] = ["1xx", "2xx", "3xx", "4xx", "5xx", "none"];

fn named(names: &[&'static str], counts: &[u64]) -> BTreeMap<&'static str, u64> {
    (names.iter().copied().zip(counts.iter().copied()))
        .filter(|&(_, count)| count > 0)
        .collect()
}

fn point((minute, counts): (u64, Counts)) -> Point {
    Point {
        t: minute * 60_000,
        count: counts.count,
        errors: counts.errors,
        triggers: named(&TRIGGERS, &counts.triggers),
        statuses: named(&STATUSES, &counts.statuses),
        duration: Duration {
            zero: counts.duration.zero(),
            buckets: counts.duration.buckets().to_vec(),
        },
    }
}

impl AppMetrics {
    /// Whether `script` is one of the App's Workers.
    pub fn knows(&self, script: &str) -> bool {
        self.logs.knows(script)
    }

    /// The figures over `range` ending now, of `worker` alone when one is
    /// named. The metrics lock is held only to copy them out.
    pub fn answer(self, range: Range, worker: Option<&str>) -> Answer {
        let end = crate::lease::now_ms();
        let start = end.saturating_sub(range.millis);
        let Read {
            series,
            dropped,
            exporter,
        } = self
            .metrics
            .read(end, &self.app, self.created, start, worker);
        Answer {
            app: self.app,
            range: range.name,
            step_seconds: range.step_seconds,
            start,
            end,
            recording: true,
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
                    points: points.into_iter().map(point).collect(),
                })
                .collect(),
            instances: [],
        }
    }
}

impl Supervisor {
    /// Every App's metrics, which the receivers record into.
    #[expect(dead_code, reason = "no receiver records yet")]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// App `name`'s metrics, refused to a deploy token whose `scope` doesn't
    /// reach the App.
    pub fn metrics_for(&self, name: &str, scope: Option<&Scope>) -> Result<AppMetrics, Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        Ok(AppMetrics {
            app: name.to_owned(),
            created: entry.created,
            metrics: self.metrics.clone(),
            logs: entry.logs.clone(),
        })
    }
}
