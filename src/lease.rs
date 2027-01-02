//! The Bucket lease: the record under `_organism/` that makes one organismd
//! the sole owner of a bucket (ADR 0006). It is taken and renewed with
//! conditional writes, so of two daemons racing for it exactly one wins, and
//! it names an expiry, so a lease left by a crashed daemon runs out.
//!
//! The expiry in the record is wall-clock time, and hosts' clocks drift, so
//! both sides keep a clock-skew margin of a sixth of the TTL: a daemon taking
//! the lease over waits until the margin past the expiry it reads, and the
//! holder fences itself the margin before that expiry, even when its storage
//! requests hang. Hosts sharing a bucket must keep their clocks within the
//! holder's margin of each other. The next one's own may be much shorter, since
//! each goes by its own TTL, so the holder counts on none of it.
//!
//! The holder goes by two clocks: the monotonic one, and the wall clock, since
//! the first stands still while the host is suspended.
//!
//! The moment organismd stops holding the lease its fence token is
//! cancelled. Every long-running path watches it, and every write to the
//! bucket runs under [`guard`], which also asks the clocks each time the write
//! goes on, so nothing mutates the bucket once another daemon may own it.

use std::ops::Deref;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use object_store::path::Path;
use object_store::{ObjectStore, PutMode, PutOptions, PutPayload, UpdateVersion};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::bucket::{self, Bucket};

const LEASE: &str = "_organism/lease.json";

/// How often the watcher looks at the wall clock, which no timer follows
/// through a suspend.
const LOOK: Duration = Duration::from_millis(100);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    holder: String,
    /// Milliseconds since the Unix epoch; 0 once the holder released it.
    expires_at: u64,
}

pub struct Lease {
    bucket: Bucket,
    bucket_name: String,
    holder: String,
    ttl: Duration,
    state: watch::Sender<State>,
    fence: CancellationToken,
}

#[derive(Clone)]
struct State {
    /// The version organismd last wrote, which the next write must replace.
    version: UpdateVersion,
    /// When organismd stops trusting the lease: the TTL less the clock-skew
    /// margin after the start of the write that set it, by this host's
    /// monotonic clock.
    fence: Instant,
    /// The expiries of the writes since `version` that got no answer. One of
    /// them may have landed, and then the lease is still organismd's.
    unanswered: Vec<u64>,
    /// The same by the wall clock: the margin before the recorded expiry, in ms
    /// since the epoch.
    fence_ms: u64,
    /// Why organismd no longer holds the lease. Once set, it never clears.
    lost: Option<String>,
}

impl State {
    /// Whether the lease holds at `now`, which the wall clock calls `now_ms`,
    /// and for `time` more.
    fn holds_for(&self, time: Duration, now: Instant, now_ms: u64) -> bool {
        self.lost.is_none()
            && now + time < self.fence
            && now_ms + (time.as_millis() as u64) < self.fence_ms
    }
}

/// Fires once organismd no longer holds the Bucket lease. The token is
/// cancelled by a task, which a host that was suspended or a process that was
/// stopped may run late as it wakes, so [`Fence::is_cancelled`] asks the clocks
/// too.
#[derive(Clone, Default)]
pub struct Fence {
    token: CancellationToken,
    /// None for a fence that only its token fires.
    state: Option<watch::Receiver<State>>,
}

impl Fence {
    pub fn is_cancelled(&self) -> bool {
        let holds = |state: &watch::Receiver<State>| {
            (state.borrow()).holds_for(Duration::ZERO, Instant::now(), now_ms())
        };
        self.token.is_cancelled() || !self.state.as_ref().is_none_or(holds)
    }
}

impl Deref for Fence {
    type Target = CancellationToken;

    fn deref(&self) -> &CancellationToken {
        &self.token
    }
}

impl From<CancellationToken> for Fence {
    fn from(token: CancellationToken) -> Self {
        Self { token, state: None }
    }
}

enum WriteError {
    /// Someone else has written the lease since organismd last did.
    Lost,
    Failed(anyhow::Error),
}

/// How far apart two hosts' clocks may be; see the module docs.
fn clock_skew_margin(ttl: Duration) -> Duration {
    ttl / 6
}

/// When a daemon whose own TTL is `ttl` may take over a lease that names
/// `expires_at`, by its clock.
fn free_at(expires_at: u64, ttl: Duration) -> u64 {
    expires_at + clock_skew_margin(ttl).as_millis() as u64
}

impl Lease {
    /// Takes the lease, or refuses while another organismd may still hold it.
    pub async fn acquire(
        bucket: Bucket,
        bucket_name: &str,
        ttl: Duration,
    ) -> anyhow::Result<Arc<Self>> {
        let stored =
            (bucket.get_versioned(&Path::from(LEASE)).await).context("read the Bucket lease")?;
        let mode = match stored {
            None => PutMode::Create,
            Some((body, version)) => {
                // An unreadable lease can't name a live holder, so it is taken
                // over like an expired one.
                if let Ok(record) = serde_json::from_slice::<Record>(&body)
                    && record.expires_at != 0
                {
                    let remaining = free_at(record.expires_at, ttl).saturating_sub(now_ms());
                    if remaining > 0 {
                        bail!(
                            "bucket {bucket_name} is leased by another organismd ({}) for {:.1}s more; stop that daemon first, or, if it crashed, start again once its lease expires",
                            record.holder,
                            remaining as f64 / 1000.0
                        );
                    }
                }
                PutMode::Update(version)
            }
        };

        let (state, _) = watch::channel(State {
            version: UpdateVersion {
                e_tag: None,
                version: None,
            },
            fence: Instant::now(),
            unanswered: Vec::new(),
            fence_ms: 0,
            lost: None,
        });
        let lease = Arc::new(Self {
            bucket,
            bucket_name: bucket_name.to_string(),
            holder: holder(),
            ttl,
            state,
            fence: CancellationToken::new(),
        });
        match lease.write(mode, ttl).await {
            Ok(()) => {
                // Watches the lease until the process exits.
                let watched = lease.clone();
                tokio::spawn(async move {
                    watched.watch().await;
                    watched.fence.cancel();
                });
                Ok(lease)
            }
            Err(WriteError::Lost) => bail!(
                "another organismd took the lease on bucket {bucket_name} first; stop that daemon first"
            ),
            Err(WriteError::Failed(error)) => Err(error.context("take the Bucket lease")),
        }
    }

    /// Renews the lease every third of its TTL until it is lost. A renewal
    /// that fails or hangs is retried on the next tick; [`Lease::fenced`]
    /// decides when the lease has run out regardless.
    pub fn spawn_renewal(self: &Arc<Self>) -> JoinHandle<()> {
        let lease = self.clone();
        tokio::spawn(async move {
            let interval = lease.ttl / 3;
            loop {
                tokio::time::sleep(interval).await;
                if lease.check().is_err() {
                    return;
                }
                match lease.replace(lease.ttl, interval).await {
                    Ok(()) => {}
                    Err(WriteError::Lost) => {
                        lease.lose(format!(
                            "lost the Bucket lease: another organismd took over bucket {}",
                            lease.bucket_name
                        ));
                        return;
                    }
                    Err(WriteError::Failed(error)) => {
                        eprintln!(
                            "organismd: renewing the Bucket lease failed, retrying: {error:#}"
                        );
                    }
                }
            }
        })
    }

    /// Whether organismd still holds the lease right now.
    pub fn check(&self) -> anyhow::Result<()> {
        let state = self.state.borrow();
        if let Some(reason) = &state.lost {
            bail!("{reason}");
        }
        if !state.holds_for(Duration::ZERO, Instant::now(), now_ms()) {
            bail!(
                "the Bucket lease on bucket {} expired before it could be renewed",
                self.bucket_name
            );
        }
        Ok(())
    }

    /// Whether organismd holds the lease now and no other can take it within
    /// `time`, whatever its TTL and even with a clock a whole skew margin ahead.
    pub fn holds_for(&self, time: Duration) -> bool {
        (self.state.borrow()).holds_for(time, Instant::now(), now_ms())
    }

    /// Cancelled once organismd no longer holds the lease, because another
    /// daemon took it, because it ran out before a renewal landed, or
    /// because organismd released it. [`Lease::check`] says why.
    pub fn fence(&self) -> Fence {
        Fence {
            token: self.fence.clone(),
            state: Some(self.state.subscribe()),
        }
    }

    /// Resolves once organismd no longer holds the lease.
    async fn watch(&self) {
        ran_out(self.state.subscribe()).await;
        if let Err(error) = self.check() {
            self.lose(format!("{error:#}"));
        }
    }

    /// Hands the lease back so another organismd can take it at once, or says
    /// why it didn't. Gives up after the TTL, when the lease has run out.
    pub async fn release(&self) {
        if let Err(error) = self.check() {
            eprintln!("organismd: the Bucket lease was not released: {error:#}");
            return;
        }
        let released = self.replace(Duration::ZERO, self.ttl).await;
        self.lose("released the Bucket lease".to_string());
        match released {
            Ok(()) => {}
            Err(WriteError::Lost) => {
                eprintln!("organismd: the Bucket lease was not released: another organismd took it")
            }
            Err(WriteError::Failed(error)) => eprintln!(
                "organismd: releasing the Bucket lease failed; it expires in at most {}s: {error:#}",
                self.ttl.as_secs()
            ),
        }
    }

    /// Replaces the lease organismd last wrote: renews it for `ttl`, or
    /// releases it when that is zero. Gives up after `timeout`. A write that
    /// got no answer may have landed, so a lost one is repeated over what is
    /// stored, but only while that is one of organismd's own unanswered
    /// writes.
    async fn replace(&self, ttl: Duration, timeout: Duration) -> Result<(), WriteError> {
        let replaced = async {
            let mut version = self.state.borrow().version.clone();
            loop {
                match self.write(PutMode::Update(version), ttl).await {
                    Err(WriteError::Lost) => {}
                    written => return written,
                }
                let stored = (self.bucket.get_versioned(&Path::from(LEASE)).await)
                    .context("read the Bucket lease")
                    .map_err(WriteError::Failed)?;
                let Some((body, stored_version)) = stored else {
                    return Err(WriteError::Lost);
                };
                let Ok(record) = serde_json::from_slice::<Record>(&body) else {
                    return Err(WriteError::Lost);
                };
                // The holder alone proves nothing, since process ids are reused.
                let own = record.holder == self.holder
                    && self.state.borrow().unanswered.contains(&record.expires_at);
                if !own {
                    return Err(WriteError::Lost);
                }
                // The release itself landed unanswered.
                if ttl.is_zero() && record.expires_at == 0 {
                    return Ok(());
                }
                version = stored_version;
            }
        };
        tokio::time::timeout(timeout, replaced)
            .await
            .unwrap_or_else(|_| {
                Err(WriteError::Failed(anyhow::anyhow!(
                    "timed out after {timeout:?}"
                )))
            })
    }

    /// What to say when the lease is left to run out instead of released, since
    /// another process may only start once a request without an answer has
    /// landed or never will; `next` is what can be done then.
    pub fn left_to_run_out(&self, next: &str) -> String {
        let wait = self.ttl + clock_skew_margin(self.ttl);
        format!(
            "The Bucket lease is not released, because a request may still reach the bucket. It runs out by itself; {next} in {} seconds.",
            wait.as_secs_f64().ceil()
        )
    }

    fn lose(&self, reason: String) {
        self.state.send_modify(|state| {
            state.lost.get_or_insert(reason);
        });
    }

    async fn write(&self, mode: PutMode, ttl: Duration) -> Result<(), WriteError> {
        let started = Instant::now();
        let record = Record {
            holder: self.holder.clone(),
            // A zero TTL releases the lease, which is free at once rather
            // than after the clock-skew margin.
            expires_at: match ttl.is_zero() {
                true => 0,
                false => now_ms() + ttl.as_millis() as u64,
            },
        };
        let body = serde_json::to_vec(&record).expect("a lease record serializes");
        // Before the write, which can be dropped at any point.
        self.state
            .send_modify(|state| state.unanswered.push(record.expires_at));
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        let written = self
            .bucket
            .store()
            .put_opts(&Path::from(LEASE), PutPayload::from(body), options)
            .await
            .map_err(anyhow::Error::from);
        match written {
            Ok(result) => {
                self.state.send_modify(|state| {
                    // A lease already given up stays given up, even if a
                    // stalled renewal lands afterwards.
                    if state.lost.is_some() {
                        return;
                    }
                    state.version = result.into();
                    state.unanswered.clear();
                    state.fence = started + ttl.saturating_sub(clock_skew_margin(ttl));
                    state.fence_ms = (record.expires_at)
                        .saturating_sub(clock_skew_margin(ttl).as_millis() as u64);
                });
                Ok(())
            }
            Err(error) if bucket::lost_race(&error) => Err(WriteError::Lost),
            Err(error) => Err(WriteError::Failed(error)),
        }
    }
}

/// Resolves once the lease in `state` is lost or has run out by either clock.
async fn ran_out(mut state: watch::Receiver<State>) {
    loop {
        let fence = {
            let state = state.borrow_and_update();
            if !state.holds_for(Duration::ZERO, Instant::now(), now_ms()) {
                return;
            }
            state.fence
        };
        tokio::select! {
            _ = tokio::time::sleep_until(fence.min(Instant::now() + LOOK).into()) => {}
            _ = state.changed() => {}
        }
    }
}

/// Runs a write to the bucket only while organismd holds the lease, and
/// abandons it, retries and all, the moment the fence fires.
pub async fn guard<T>(
    fence: &Fence,
    write: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    (until_lost(fence, || !fence.is_cancelled(), write).await).unwrap_or_else(|| {
        Err(anyhow::anyhow!(
            "organismd no longer holds the Bucket lease"
        ))
    })
}

/// What `work` comes to, or None once `fence` fires or `holds` says no, which
/// is asked each time before the work goes on.
pub async fn until_lost<T>(
    fence: &CancellationToken,
    holds: impl Fn() -> bool,
    work: impl Future<Output = T>,
) -> Option<T> {
    let (mut fired, mut work) = (pin!(fence.cancelled()), pin!(work));
    std::future::poll_fn(|cx| {
        if fired.as_mut().poll(cx).is_ready() || !holds() {
            return Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    })
    .await
}

/// Names this daemon in the lease, for the refusal another one prints.
fn holder() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|host| host.trim().to_string())
        .unwrap_or_else(|_| "unknown host".to_string());
    format!("pid {} on {host}", std::process::id())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is before the Unix epoch")
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the wall clock says at the `now` of [`taken`].
    const TAKEN: u64 = 1_000_000;

    /// A lease of `ttl` seconds taken at `now`.
    fn taken(now: Instant, ttl: u64) -> State {
        let ttl = Duration::from_secs(ttl);
        let lasts = ttl - clock_skew_margin(ttl);
        State {
            version: UpdateVersion {
                e_tag: None,
                version: None,
            },
            fence: now + lasts,
            unanswered: Vec::new(),
            fence_ms: TAKEN + lasts.as_millis() as u64,
            lost: None,
        }
    }

    #[test]
    fn a_lease_holds_up_to_its_margin_by_either_clock() {
        let start = Instant::now();
        // How long after taking the lease, for how long more, and whether.
        for (ttl, after, time, holds) in [
            (30, 0, 24_999, true),
            (30, 0, 25_000, false),
            (30, 8_999, 16_000, true),
            (30, 9_000, 16_000, false),
            (30, 24_999, 0, true),
            (30, 25_000, 0, false),
            (3, 0, 16_000, false),
        ] {
            let state = taken(start, ttl);
            let (later, time) = (Duration::from_millis(after), Duration::from_millis(time));
            let holds_at = |now, now_ms| state.holds_for(time, now, now_ms);
            assert_eq!(
                holds_at(start + later, TAKEN + after),
                holds,
                "{ttl} {after} {time:?}"
            );
            // Each clock alone ends it, as when a suspend stops the other.
            assert_eq!(holds_at(start, TAKEN + after), holds);
            assert_eq!(holds_at(start + later, TAKEN), holds);
        }
    }

    #[test]
    fn no_successor_takes_a_lease_within_the_time_it_holds_for() {
        let start = Instant::now();
        let time = 16_000;
        for ttl in [30, 60, 300] {
            let state = taken(start, ttl);
            let holds = |after| {
                let now = start + Duration::from_millis(after);
                state.holds_for(Duration::from_millis(time), now, TAKEN + after)
            };
            let last = (0..ttl * 1000).rev().find(|after| holds(*after)).unwrap();
            let skew = clock_skew_margin(Duration::from_secs(ttl)).as_millis() as u64;
            for next in [3, 30, 300] {
                let free = free_at(TAKEN + ttl * 1000, Duration::from_secs(next));
                // By this host's clock, when the other's is a margin ahead.
                assert!(TAKEN + last + time < free - skew, "{ttl} {next}");
            }
        }
    }

    #[test]
    fn a_lost_lease_holds_for_no_time() {
        let now = Instant::now();
        let mut state = taken(now, 30);
        state.lost = Some("another organismd took it".into());
        assert!(!state.holds_for(Duration::ZERO, now, TAKEN));
    }

    /// A lease whose monotonic clock has an hour left, as after a suspend, and
    /// whose wall clock has `ms`.
    fn suspended(ms: u64) -> watch::Sender<State> {
        let now = Instant::now();
        watch::Sender::new(State {
            fence: now + Duration::from_secs(3600),
            fence_ms: now_ms() + ms,
            ..taken(now, 30)
        })
    }

    #[tokio::test]
    async fn the_watcher_sees_the_wall_clock_pass_the_lease() {
        let state = suspended(300);
        let mut watched = pin!(ran_out(state.subscribe()));
        let wait = Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, &mut watched).await.is_err());
        let wait = Duration::from_secs(5);
        assert!(tokio::time::timeout(wait, &mut watched).await.is_ok());
    }

    #[tokio::test]
    async fn a_write_goes_no_further_once_the_lease_ran_out_though_nothing_fired() {
        let state = suspended(3_600_000);
        let fence = Fence {
            state: Some(state.subscribe()),
            ..Fence::default()
        };
        assert_eq!(guard(&fence, async { Ok(1) }).await.unwrap(), 1);
        let (wake, woken) = tokio::sync::oneshot::channel::<()>();
        let went_on = std::cell::Cell::new(false);
        let write = guard(&fence, async {
            let _ = woken.await;
            went_on.set(true);
            Ok(())
        });
        let wakes = async {
            tokio::task::yield_now().await;
            state.send_modify(|state| state.fence_ms = now_ms());
            wake.send(()).unwrap();
        };
        assert!(tokio::join!(write, wakes).0.is_err());
        assert!(!went_on.get());
        // Nor does a new one begin.
        assert!(fence.is_cancelled() && !fence.token.is_cancelled());
        assert!(guard(&fence, async { Ok(()) }).await.is_err());
    }
}
