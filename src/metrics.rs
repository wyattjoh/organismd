//! Per-App request metrics, counted from the spans each Instance's workerd
//! exports (ADR 0036). Kept in memory, within a fixed limit.

// The receiver that calls the recording methods, and the decode that builds
// their invocations, are not wired in yet.
#![expect(dead_code, reason = "nothing records yet")]

mod histogram;
mod invocation;
mod store;

pub use histogram::SCALE;
pub use invocation::{Invocation, Source, Trigger};
pub use store::{Counts, Metrics, Read};
