//! organismd's log lines, the forwarding of a child process's output into
//! them, and each App's recent Instance output, kept for `GET /apps/{name}/logs`.

#![allow(
    dead_code,
    reason = "INFRA-483 seam: the ring buffer and line parser await workerd Instance output capture"
)]

use std::collections::{BTreeSet, VecDeque};
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::app;

/// Copies a child's output to organismd's, one prefixed line at a time,
/// showing each line to `inspect` first.
pub async fn pass_through(
    stream: impl AsyncRead + Unpin,
    prefix: String,
    stderr: bool,
    mut inspect: impl FnMut(&str),
) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        log_line(stderr, &prefix, &line);
        inspect(&line);
    }
}

pub fn log_line(stderr: bool, prefix: &str, line: &str) {
    // A closed stdout must not take the daemon down with it.
    let _ = if stderr {
        writeln!(std::io::stderr().lock(), "{prefix} {line}")
    } else {
        writeln!(std::io::stdout().lock(), "{prefix} {line}")
    };
}

/// The most lines an App's buffer holds.
pub const MAX_LINES: usize = 2000;

/// The most bytes of text an App's buffer holds.
pub const MAX_BYTES: usize = 1024 * 1024;

/// The longest message kept whole; a longer one is cut at a character
/// boundary.
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// How many live lines a slow reader may fall behind before it skips some.
/// The lines its lag holds stay alive after the ring drops them, so this
/// bounds them to `LIVE_CAPACITY * MAX_MESSAGE_BYTES` (1 MiB) beside the
/// ring's [`MAX_BYTES`].
pub const LIVE_CAPACITY: usize = 128;

/// Which of an Instance's outputs a line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// A line's level. A Worker's `console.error` and `console.warn` are
/// `error` and `warn`; its other `console` methods are all `log`, since
/// workerd prints them alike. organismd's own lines keep their tracing level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Debug,
    Info,
    Log,
    Warn,
    Error,
}

/// One line of an App's Instance output as `GET /apps/{name}/logs` answers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    /// When organismd read it, in milliseconds since the Unix epoch.
    pub ts: u64,
    /// The Instance's id, `<app>.<generation>`.
    pub node: String,
    pub stream: Stream,
    pub level: Level,
    /// The Worker that printed it, or `null` for a line no Worker claims.
    pub worker: Option<String>,
    pub message: String,
}

impl Line {
    fn bytes(&self) -> usize {
        self.node.len() + self.message.len() + self.worker.as_ref().map_or(0, String::len)
    }

    /// Whether the view of `worker` shows the line: every line without a
    /// Worker, all of them, else the Worker's own and the Instance's.
    pub fn shown_for(&self, worker: Option<&str>) -> bool {
        match (worker, &self.worker) {
            (None, _) | (_, None) => true,
            (Some(wanted), Some(printed)) => wanted == printed,
        }
    }
}

/// A line of an Instance's output as it was read, before its App checks
/// the Worker it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub level: Level,
    pub message: String,
    /// The script a Worker's console line is tagged with (ADR 0018), its
    /// tag taken off `message`.
    pub worker: Option<String>,
}

/// A Worker's console message as its Entry wrapper tags it (ADR 0018),
/// `[organism:<script>] <text>`: the script and the text, or `None` for a
/// message without a well-formed tag.
fn worker_tag(message: &str) -> Option<(&str, &str)> {
    let rest = message.strip_prefix("[organism:")?;
    let (script, text) = rest.split_once(']')?;
    let text = match text.strip_prefix(' ') {
        Some(text) => text,
        None if text.is_empty() => text,
        None => return None,
    };
    // A script name follows App names' rules (ADR 0018).
    app::validate_name(script).is_ok().then_some((script, text))
}

/// An App's recent Instance output, across its Instances and Rolls: the last
/// [`MAX_LINES`] lines holding at most [`MAX_BYTES`] of text, oldest
/// dropped first, and every new line for anyone following. In memory only;
/// dropped with the App.
pub struct AppLogs {
    ring: Mutex<Ring>,
    /// The scripts of the App's Workers, the only ones a line's tag may
    /// name.
    scripts: Mutex<BTreeSet<String>>,
    live: broadcast::Sender<Arc<Line>>,
    closed: CancellationToken,
}

#[derive(Default)]
struct Ring {
    lines: VecDeque<Arc<Line>>,
    bytes: usize,
}

impl Default for AppLogs {
    fn default() -> Self {
        Self {
            ring: Mutex::default(),
            scripts: Mutex::default(),
            live: broadcast::channel(LIVE_CAPACITY).0,
            closed: CancellationToken::new(),
        }
    }
}

impl AppLogs {
    /// Sets the scripts of the App's Workers; a line tagged with any other
    /// is an Instance line (ADR 0018).
    pub fn set_scripts(&self, scripts: impl IntoIterator<Item = String>) {
        *self.scripts.lock().unwrap() = scripts.into_iter().collect();
    }

    /// Whether `script` is one of the App's Workers.
    pub fn knows(&self, script: &str) -> bool {
        self.scripts.lock().unwrap().contains(script)
    }

    /// Keeps a line of `node`'s output, read now. A tag naming none of the
    /// App's Workers stays in the message.
    pub fn push(&self, node: &str, stream: Stream, parsed: Parsed) {
        let Parsed {
            level,
            mut message,
            mut worker,
        } = parsed;
        if let Some(script) =
            worker.take_if(|script| !self.scripts.lock().unwrap().contains(script))
        {
            message = format!("[organism:{script}] {message}");
        }
        if message.len() > MAX_MESSAGE_BYTES {
            let mut end = MAX_MESSAGE_BYTES;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        self.keep(Line {
            ts,
            node: node.to_owned(),
            stream,
            level,
            worker,
            message,
        });
    }

    fn keep(&self, line: Line) {
        let line = Arc::new(line);
        let mut ring = self.ring.lock().unwrap();
        ring.bytes += line.bytes();
        ring.lines.push_back(line.clone());
        while ring.lines.len() > MAX_LINES || ring.bytes > MAX_BYTES {
            let Some(oldest) = ring.lines.pop_front() else {
                break;
            };
            ring.bytes -= oldest.bytes();
        }
        // Sent under the lock, so a follower sees each line exactly once,
        // in the backlog or live.
        let _ = self.live.send(line);
    }

    /// The buffered lines, oldest first, and every line after them.
    pub fn follow(&self) -> (Vec<Arc<Line>>, broadcast::Receiver<Arc<Line>>) {
        let ring = self.ring.lock().unwrap();
        (ring.lines.iter().cloned().collect(), self.live.subscribe())
    }

    /// Ends every follower's stream; the App is gone.
    pub fn close(&self) {
        self.closed.cancel();
    }

    /// Resolves once the App is gone.
    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance_line(level: Level, message: impl Into<String>) -> Parsed {
        Parsed {
            level,
            message: message.into(),
            worker: None,
        }
    }

    fn line(worker: Option<&str>) -> Line {
        Line {
            ts: 0,
            node: "app.0".into(),
            stream: Stream::Stdout,
            level: Level::Log,
            worker: worker.map(str::to_owned),
            message: "m".into(),
        }
    }

    #[test]
    fn a_workers_view_holds_its_own_lines_and_the_nodes() {
        let all = [line(Some("shop")), line(Some("shop-api")), line(None)];
        let shown = |worker| {
            all.iter()
                .map(|line| line.shown_for(worker))
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(None), [true, true, true]);
        assert_eq!(shown(Some("shop-api")), [false, true, true]);
        assert_eq!(shown(Some("blog")), [false, false, true]);
    }

    fn messages(logs: &AppLogs) -> Vec<String> {
        logs.follow()
            .0
            .iter()
            .map(|line| line.message.clone())
            .collect()
    }

    #[test]
    fn the_oldest_lines_go_past_the_line_cap() {
        let logs = AppLogs::default();
        for n in 0..MAX_LINES + 5 {
            logs.push(
                "app.0",
                Stream::Stdout,
                instance_line(Level::Log, n.to_string()),
            );
        }
        let kept = messages(&logs);
        assert_eq!(kept.len(), MAX_LINES);
        assert_eq!(kept.first().map(String::as_str), Some("5"));
        assert_eq!(
            kept.last().map(String::as_str),
            Some((MAX_LINES + 4).to_string().as_str())
        );
    }

    #[test]
    fn the_oldest_lines_go_past_the_byte_cap() {
        let logs = AppLogs::default();
        // Each line is its Instance's id and a full-sized message.
        let line = MAX_MESSAGE_BYTES + "app.0".len();
        let fits = MAX_BYTES / line;
        for n in 0..fits + 3 {
            let message = format!("{n:0>width$}", width = MAX_MESSAGE_BYTES);
            logs.push("app.0", Stream::Stdout, instance_line(Level::Log, message));
        }
        let kept = messages(&logs);
        assert_eq!(kept.len(), fits);
        assert_eq!(kept[0].trim_start_matches('0'), "3");
    }

    #[test]
    fn long_messages_are_cut_at_a_character_boundary() {
        let logs = AppLogs::default();
        logs.push(
            "app.0",
            Stream::Stderr,
            instance_line(Level::Log, "é".repeat(MAX_MESSAGE_BYTES)),
        );
        let kept = messages(&logs);
        assert_eq!(kept[0].len(), MAX_MESSAGE_BYTES);
        assert!(kept[0].chars().all(|c| c == 'é'));
    }

    #[test]
    fn followers_get_the_backlog_then_each_new_line_once() {
        let logs = AppLogs::default();
        logs.push("app.0", Stream::Stdout, instance_line(Level::Log, "before"));
        let (backlog, mut live) = logs.follow();
        logs.push("app.1", Stream::Stderr, instance_line(Level::Warn, "after"));
        assert_eq!(backlog.len(), 1);
        assert_eq!(backlog[0].message, "before");
        let next = live.try_recv().expect("a live line");
        assert_eq!(
            (
                next.node.as_str(),
                next.stream,
                next.level,
                next.message.as_str()
            ),
            ("app.1", Stream::Stderr, Level::Warn, "after")
        );
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn a_line_serializes_with_a_null_worker() {
        let line = Line {
            ts: 1,
            node: "app.0".into(),
            stream: Stream::Stdout,
            level: Level::Warn,
            worker: None,
            message: "hi".into(),
        };
        assert_eq!(
            serde_json::to_value(&line).unwrap(),
            serde_json::json!({
                "ts": 1,
                "node": "app.0",
                "stream": "stdout",
                "level": "warn",
                "worker": null,
                "message": "hi",
            })
        );
    }
}
