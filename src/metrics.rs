//! Per-App request metrics, counted from the spans each Instance's workerd
//! exports to a socket of its own (ADR 0036). Kept in memory, within a fixed
//! limit, and stored in the bucket. An App and its Instance are untrusted: nothing they send may block,
//! crash or grow organismd without a bound.

mod errors;
mod histogram;
mod invocation;
mod otlp;
pub mod receiver;
mod ring;
pub mod saver;
mod store;

/// An hour in Unix milliseconds.
pub const HOUR_MS: u64 = 60 * 60 * 1000;

pub use errors::{Errors, OTHER, is_unprintable, printable};
pub use histogram::SCALE;
pub use invocation::{Invocation, Source, Trigger};
pub use ring::{Slices, roll_up};
pub use store::{Counts, InstanceKey, Metrics, Read, Usage};
