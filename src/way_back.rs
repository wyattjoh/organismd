//! `organismctl layout back`: takes Apps' stored data from layout 2 back to
//! layout 1 while organismd is stopped, so that an earlier organismd can serve
//! them again (ADR 0033). [`crate::layout::back`] holds the steps in an App's
//! Prefix.
//!
//! It holds the Bucket lease as organismd does, so neither runs beside the
//! other, and every write is fenced by it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use tokio_util::sync::CancellationToken;

use crate::bucket::Bucket;
use crate::config::{self, Config};
use crate::daemon;
use crate::layout::back::{self, Report, Run};
use crate::layout::{Error, Result};
use crate::lease::Lease;
use crate::registry::{Layout, Record, Registry};
use crate::secrets;
use crate::storage::AppCredentials;

/// How long a stop waits for the requests under way.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The record's layout from before the first change to the App's Prefix until
/// the last is checked. No organismd serves or converts an App with either.
const MARKER: Layout = Layout {
    number: 2,
    converting_to: Some(1),
};
/// [`MARKER`] where a conversion to layout 2 was cut short and is undone.
const UNDO_MARKER: Layout = Layout {
    number: 1,
    converting_to: Some(1),
};

impl Run {
    /// The record's layout while this run is unfinished.
    fn marker(self) -> Layout {
        match self {
            Run::Undo => UNDO_MARKER,
            Run::First | Run::Resumed => MARKER,
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Take stored data from layout 2 back to layout 1, for an earlier
    /// organismd. Stop organismd first.
    Back {
        /// The daemon's JSONC config file.
        #[arg(long, env = "ORGANISM_CONFIG", default_value_os_t = config::default_config_path())]
        config: PathBuf,
        #[command(flatten)]
        which: Which,
    },
}

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
pub struct Which {
    /// Only this App.
    #[arg(long, value_name = "NAME")]
    app: Option<String>,
    /// Every App.
    #[arg(long)]
    all: bool,
}

/// Runs the command and returns its exit code: 1 when any App failed.
pub async fn run(command: Command) -> anyhow::Result<i32> {
    let Command::Back { config, which } = command;
    daemon::forbid_dumps()?;
    let config = Config::load(&config)?;
    secrets::refuse_identity_env()?;
    let (credentials, _, apps) = daemon::load_credentials(&config)?;
    let (bucket, lease, renewal) = daemon::take_lease(&config, &credentials).await?;
    let stop = CancellationToken::new();
    let requested = daemon::shutdown_requested();
    tokio::spawn({
        let stop = stop.clone();
        async move {
            requested.await;
            stop.cancel();
        }
    });
    let way_back = WayBack {
        registry: Registry::new(bucket.clone()),
        bucket,
        apps,
        lease: lease.clone(),
        stop,
    };
    let ended = way_back.apps(which.app).await;
    let given_up = way_back.stop.is_cancelled() || lease.check().is_err();
    // Until here, so that the lease never lapses while an App is under way.
    renewal.abort();
    // It may still be recording the lease's version, which the release needs.
    let _ = renewal.await;
    if let Err(error) = lease.check() {
        eprintln!("error: {error:#}");
    } else if ended.as_ref().is_ok_and(|ended| ended.unsettled) {
        eprintln!("{}", lease.left_to_run_out("run this command again"));
    } else {
        lease.release().await;
    }
    let code = i32::from(ended?.failed);
    if given_up {
        // Returning would wait for a replay that is still at work.
        std::process::exit(code);
    }
    Ok(code)
}

/// What became of all Apps.
#[derive(Default)]
struct Ended {
    /// Any was not taken back.
    failed: bool,
    /// A request of any may still land.
    unsettled: bool,
}

/// Why an App was not taken back.
struct Failure {
    error: Error,
    /// A request may still land.
    unsettled: bool,
}

impl<E: Into<Error>> From<E> for Failure {
    fn from(error: E) -> Self {
        let error = error.into();
        Self {
            unsettled: matches!(error, Error::Retry(_)),
            error,
        }
    }
}

struct WayBack {
    registry: Registry,
    /// organismd's own, fenced by the lease.
    bucket: Bucket,
    apps: AppCredentials,
    lease: Arc<Lease>,
    stop: CancellationToken,
}

impl WayBack {
    /// Takes back the App `only`, or every App, one after another: each holds
    /// its alarm index in memory. Prints a line for each.
    async fn apps(&self, only: Option<String>) -> anyhow::Result<Ended> {
        let listed = async { Ok::<_, Error>(self.registry.names().await?) };
        let mut names = self.until_stopped(listed).await?;
        if let Some(only) = only {
            names.retain(|name| *name == only);
            anyhow::ensure!(!names.is_empty(), "there is no App {only}");
        }
        let mut ended = Ended::default();
        for name in names {
            if self.stop.is_cancelled() || self.lease.check().is_err() {
                println!("App {name}: not begun, because the command had to stop");
                ended.failed = true;
                continue;
            }
            match self.until_stopped(self.app(&name)).await {
                Ok(line) => println!("App {name}: {line}"),
                Err(Failure { error, unsettled }) => {
                    ended.failed = true;
                    ended.unsettled |= unsettled;
                    // The error's own Display escapes what the App may have named.
                    let what = match error {
                        Error::Refused(_) => "failed",
                        Error::Retry(_) => "not finished, run the command again",
                    };
                    println!("App {name}: {what}: {error}");
                }
            }
        }
        Ok(ended)
    }

    /// Runs `work`, or gives it up once the lease is lost, or [`STOP_GRACE`]
    /// after a stop. `work` itself starts no request after a stop.
    async fn until_stopped<T, E: From<Error>>(
        &self,
        work: impl Future<Output = std::result::Result<T, E>>,
    ) -> std::result::Result<T, E> {
        tokio::select! {
            biased;
            () = self.bucket.fence().cancelled() => {
                let lost = self.lease.check().err().map(Error::Retry);
                Err(lost.unwrap_or_else(stopped).into())
            }
            () = async {
                self.stop.cancelled().await;
                tokio::time::sleep(STOP_GRACE).await;
            } => Err(stopped().into()),
            done = work => done,
        }
    }

    /// Takes the App `name` back and says what it did.
    async fn app(&self, name: &str) -> std::result::Result<String, Failure> {
        let started = Instant::now();
        let record = match self.registry.get(name).await {
            Ok(record) => record.with_context(|| format!("App {name}'s record is gone"))?,
            // Reading it again changes nothing.
            Err(error) if error.is::<serde_json::Error>() => {
                return Err(Error::Refused(format!("{error:#}")).into());
            }
            Err(error) => return Err(Error::Retry(error).into()),
        };
        if record.app.name != name {
            return Err(Error::Refused(format!("its record names App {}", record.app.name)).into());
        }
        if record.deleted {
            return Ok("skipped, because it is deleted".to_string());
        }
        if record.deleting {
            return Ok("skipped, because its delete has not finished".to_string());
        }
        if let Some(copying) = &record.copying {
            if copying.unfinished().is_some() {
                return Err(Error::Refused(format!(
                    "an import of its {} objects began to write and is not complete; start this organismd, run the same import again or `organismctl do {name} discard`, stop it again, and then run this command",
                    copying.class.class_name
                ))
                .into());
            }
            return Err(Error::Refused(format!(
                "a copy of its {} objects was cut short; start this organismd, which finishes it and starts the App, stop it again, and then run this command",
                copying.class.class_name
            ))
            .into());
        }
        let run = match (record.layout.number, record.layout.converting_to) {
            (1, None) => return Ok("already in layout 1".to_string()),
            (2, None) => Run::First,
            (2, Some(1)) => Run::Resumed,
            (1, Some(1 | 2)) => Run::Undo,
            (number, to) => {
                let to = to.map_or_else(String::new, |to| format!(", converting to layout {to}"));
                return Err(Error::Refused(format!(
                    "its stored data is in layout {number}{to}, which this organismctl can't take back"
                ))
                .into());
            }
        };
        if !record.is_workerd() {
            return Err(Error::Refused("it is no workerd App".to_string()).into());
        }
        let own_bucket = self.apps.bucket(name).is_some();
        let bucket = self.apps.prefix_bucket(name, &self.bucket)?;
        let report = take_back(&self.registry, &bucket, own_bucket, record, run, &self.stop);
        Ok(finished(&report.await?, started.elapsed()))
    }
}

/// Takes the App of `record` back: checks what is stored in `bucket`, records
/// the marker, converts, and records layout 1. `own_bucket` when `bucket` is
/// the App's own.
async fn take_back(
    registry: &Registry,
    bucket: &Bucket,
    own_bucket: bool,
    record: Record,
    run: Run,
    stop: &CancellationToken,
) -> std::result::Result<Report, Failure> {
    let name = record.app.name.clone();
    // A bucket of the App's own is made at its first launch, so one that never
    // launched may have none, and nothing to convert.
    let never_launched =
        run == Run::First && record.deployed.is_none() && own_bucket && bucket.missing().await?;
    let (record, report) = if never_launched {
        (record, Report::default())
    } else {
        let plan = back::inspect(bucket, &name, run, stop).await?;
        let record = match record.layout == run.marker() {
            true => record,
            false => record_layout(registry, record, run.marker(), stop).await?,
        };
        // A refusal may come while a request beside it got no answer.
        let converted = back::convert(bucket, &name, plan, stop).await;
        let report = converted.map_err(|error| Failure {
            error,
            unsettled: true,
        })?;
        (record, report)
    };
    record_layout(registry, record, Layout::of(1), stop).await?;
    Ok(report)
}

/// Writes `record` with `layout` over the version it was read at, and returns
/// it only once the bucket is known to hold it.
async fn record_layout(
    registry: &Registry,
    record: Record,
    layout: Layout,
    stop: &CancellationToken,
) -> Result<Record> {
    if stop.is_cancelled() {
        return Err(stopped());
    }
    let next = Record {
        layout,
        ..record.clone()
    };
    let error = match registry.put(&next, record.stored.clone()).await {
        Ok(version) => {
            return Ok(Record {
                stored: Some(version),
                ..next
            });
        }
        Err(error) => error,
    };
    // It may have landed unheard. Nothing else writes the record while this
    // process holds the lease.
    let name = &next.app.name;
    let now = (registry.get(name).await).with_context(|| {
        format!("find out whether the bucket took a write that failed: {error:#}")
    })?;
    match now {
        Some(now) if content(&now) == content(&next) => Ok(now),
        _ => Err(Error::Retry(error)),
    }
}

/// What `record` says, whichever write of it is stored.
fn content(record: &Record) -> serde_json::Value {
    let record = Record {
        nonce: String::new(),
        ..record.clone()
    };
    serde_json::to_value(record).expect("a Registry record serializes")
}

fn stopped() -> Error {
    Error::Retry(anyhow!("the command was stopped"))
}

fn finished(report: &Report, took: Duration) -> String {
    let mut line = format!(
        "back in layout 1: {} objects and {} alarms in {:.1} s",
        report.objects,
        report.alarms,
        took.as_secs_f64()
    );
    if report.without_record > 0 {
        line.push_str(&format!(
            "; {} objects without a record left as they are",
            report.without_record
        ));
    }
    if report.rows_left_out > 0 {
        line.push_str(&format!(
            "; {} alarms of such objects left out",
            report.rows_left_out
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::http::{Method, StatusCode};

    use super::*;
    use crate::config::Credentials;

    /// A bucket whose store keeps every body written, and answers a listing
    /// as one that does not exist.
    async fn missing_bucket() -> (Bucket, Arc<Mutex<Vec<String>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let writes = written.clone();
        let answer = move |method: Method, body: String| async move {
            match method {
                Method::PUT => {
                    writes.lock().unwrap().push(body);
                    (StatusCode::OK, [("etag", "\"new\"")], "")
                }
                _ => (
                    StatusCode::NOT_FOUND,
                    [("etag", "\"none\"")],
                    "<Error><Code>NoSuchBucket</Code></Error>",
                ),
            }
        };
        let router = axum::Router::new().fallback(answer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        let config = Config::parse(&format!(
            r#"{{ "bucket": "own", "region": "auto", "endpoint": "http://{address}", "budget": {{ "memoryMb": 1024 }} }}"#
        ));
        let credentials = Credentials {
            access_key_id: "id".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        let bucket = Bucket::new(&config.unwrap(), &credentials).unwrap();
        (bucket, written)
    }

    #[tokio::test]
    async fn an_app_that_never_launched_without_its_bucket_only_gets_its_record_changed() {
        let (bucket, written) = missing_bucket().await;
        let record = serde_json::json!({
            "app": { "name": "shop" }, "runtime": "workerd", "generation": 0, "port": 1,
            "layout": { "number": 2 },
        });
        let mut record: Record = serde_json::from_value(record).unwrap();
        record.stored = Some(object_store::UpdateVersion {
            e_tag: Some("\"old\"".into()),
            version: None,
        });
        let registry = Registry::new(bucket.clone());
        let stop = CancellationToken::new();
        let report = take_back(&registry, &bucket, true, record, Run::First, &stop).await;
        assert_eq!(report.ok(), Some(Report::default()));
        let written = written.lock().unwrap();
        assert_eq!(written.len(), 1, "{written:?}");
        assert!(!written[0].contains("layout"), "{written:?}");
    }
}
