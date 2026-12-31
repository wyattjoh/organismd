//! Per-App request metrics, counted from the spans each Instance's workerd
//! exports to a socket of its own (ADR 0036). Kept in memory, within a fixed
//! limit. An App and its Instance are untrusted: nothing they send may block,
//! crash or grow organismd without a bound.

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "stored metrics will merge and read percentiles")
)]
mod histogram;
#[expect(
    dead_code,
    reason = "nothing counts by the generation a batch came from"
)]
mod invocation;
mod otlp;
pub mod receiver;
mod store;

pub use histogram::SCALE;
pub use invocation::{Invocation, Source, Trigger};
pub use store::{Counts, Metrics, Read};
