//! What a receiver learns about one finished Worker invocation.

use super::errors::Failure;

/// The Instance a batch came from. Its socket tells organismd this; the spans
/// themselves name no Version and are not trusted to name an App.
#[derive(Clone, Debug)]
pub struct Source {
    pub app: String,
    /// The App's incarnation: `Record::created`.
    pub created: u64,
    pub generation: u64,
    pub version: String,
    /// The scripts of the App's Workers, the only services that are counted.
    pub workers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Trigger {
    Http,
    Service,
    Queue,
    Cron,
    Other,
}

impl Trigger {
    /// Each one's name in the API, at its [`Trigger::index`].
    pub const NAMES: [&'static str; 5] = ["http", "service", "queue", "cron", "other"];

    /// Where [`Counts::triggers`](super::Counts::triggers) counts it.
    pub fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Invocation {
    /// An index into `Source::workers`.
    pub worker: usize,
    pub trigger: Trigger,
    /// The HTTP status, for an invocation that answered one.
    pub status: Option<u16>,
    /// Whether the outcome was `ok`. An error is this being false, or a 5xx.
    pub ok: bool,
    /// When it ended, in Unix milliseconds, as the Instance says.
    pub ended_ms: u64,
    pub duration_us: u64,
    /// What it failed with, cleaned, when its outcome was not `ok`.
    pub error: Option<Box<Failure>>,
}
