//! organismd's log lines, the forwarding of a child process's output into
//! them, and each App's recent Node output, kept for `GET /apps/{name}/logs`.

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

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
const LIVE_CAPACITY: usize = 1024;

/// Which of a Node's outputs a line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// A line's level. A Worker's `console.error` and `console.warn` are
/// `error` and `warn`; its other `console` methods are all `log`, since
/// celld prints them alike. celld's own lines keep their tracing level,
/// though [`Parser`] keeps none below INFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Debug,
    Info,
    Log,
    Warn,
    Error,
}

/// One line of an App's Node output as `GET /apps/{name}/logs` answers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    /// When organismd read it, in milliseconds since the Unix epoch.
    pub ts: u64,
    /// The Node's id, `<app>.<generation>`.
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
}

/// Recovers each line's level and message from one of a Node's outputs.
/// A line not in celld's format continues the line before it, as the rest
/// of a multi-line message does, and takes its level.
///
/// A line celld writes below INFO is left to the journal, with its rest:
/// an App's `RUST_LOG` can raise celld's dependencies to DEBUG or TRACE,
/// where HTTP clients print request headers, such as the `Authorization`
/// carrying an App token or a storage session token.
#[derive(Default)]
pub struct Parser {
    last: Option<Level>,
    dropping: bool,
}

impl Parser {
    /// The line's level and message, or `None` for one kept out of the
    /// App's logs.
    pub fn parse(&mut self, line: &str) -> Option<(Level, String)> {
        let Some((level, message, console)) = celld_line(line) else {
            if self.dropping {
                return None;
            }
            return Some((self.last.unwrap_or(Level::Log), line.to_owned()));
        };
        self.dropping = !console && level == Level::Debug;
        if self.dropping {
            return None;
        }
        self.last = Some(level);
        Some((level, message))
    }
}

/// A line celld's tracing wrote, `<timestamp> <LEVEL> [<spans>: ]<target>:
/// <message>`: a Worker's console line (target `cell_console`) as its
/// message with its level recovered from the `ERROR `/`WARN ` prefix celld
/// gives it, any other as `<target>: <message>` at its tracing level; and
/// whether it was a Worker's.
fn celld_line(line: &str) -> Option<(Level, String, bool)> {
    let (timestamp, rest) = line.split_once(' ')?;
    if !timestamp.starts_with(|c: char| c.is_ascii_digit()) || !timestamp.contains('T') {
        return None;
    }
    let (level, rest) = rest.trim_start().split_once(' ')?;
    let level = match level {
        "TRACE" | "DEBUG" => Level::Debug,
        "INFO" => Level::Info,
        "WARN" => Level::Warn,
        "ERROR" => Level::Error,
        _ => return None,
    };
    let console = rest.strip_prefix("cell_console:").or_else(|| {
        rest.split_once(": cell_console:")
            .map(|(_, message)| message)
    });
    let Some(message) = console else {
        return Some((level, rest.to_owned(), false));
    };
    let message = message.strip_prefix(' ').unwrap_or(message);
    Some(if let Some(message) = message.strip_prefix("ERROR ") {
        (Level::Error, message.to_owned(), true)
    } else if let Some(message) = message.strip_prefix("WARN ") {
        (Level::Warn, message.to_owned(), true)
    } else {
        (Level::Log, message.to_owned(), true)
    })
}

/// An App's recent Node output, across its Nodes and Rolls: the last
/// [`MAX_LINES`] lines holding at most [`MAX_BYTES`] of text, oldest
/// dropped first, and every new line for anyone following. In memory only;
/// dropped with the App.
pub struct AppLogs {
    ring: Mutex<Ring>,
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
            live: broadcast::channel(LIVE_CAPACITY).0,
            closed: CancellationToken::new(),
        }
    }
}

impl AppLogs {
    /// Keeps a line of `node`'s output, read now.
    pub fn push(&self, node: &str, stream: Stream, (level, mut message): (Level, String)) {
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
            worker: None,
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

    #[test]
    fn worker_console_lines_recover_their_level() {
        let mut parser = Parser::default();
        let cases = [
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: hello there",
                Level::Log,
                "hello there",
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: ERROR it broke",
                Level::Error,
                "it broke",
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: WARN careful",
                Level::Warn,
                "careful",
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO request{id=7}: cell_console: WARN in a span",
                Level::Warn,
                "in a span",
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: ",
                Level::Log,
                "",
            ),
            (
                "2026-10-14T18:00:00.123456Z  WARN celld::fleet: lease renewal slow",
                Level::Warn,
                "celld::fleet: lease renewal slow",
            ),
            (
                "2026-10-14T18:00:00.123456Z ERROR celld: bucket unreachable",
                Level::Error,
                "celld: bucket unreachable",
            ),
        ];
        for (line, level, message) in cases {
            assert_eq!(
                parser.parse(line),
                Some((level, message.to_owned())),
                "{line}"
            );
        }
    }

    #[test]
    fn debug_and_trace_lines_stay_in_the_journal() {
        // An App's `RUST_LOG` can raise celld's dependencies to DEBUG or
        // TRACE, where an HTTP client dumps request headers: an App token's
        // `Authorization` or a storage session token.
        let mut parser = Parser::default();
        let dropped = [
            "2026-10-14T18:00:00.123456Z TRACE hyper::proto::h1::role: headers authorization: Bearer 0123456789abcdef.secret",
            // The rest of a dropped line goes with it.
            "    x-amz-security-token: FwoGZXIvYXdzEJr",
            "2026-10-14T18:00:00.123456Z DEBUG celld::js: compiled",
        ];
        for line in dropped {
            assert_eq!(parser.parse(line), None, "{line}");
        }
        // The next line celld writes at INFO or above is kept again.
        assert_eq!(
            parser.parse("2026-10-14T18:00:00.123456Z  INFO cell_console: back"),
            Some((Level::Log, "back".to_owned()))
        );
        assert_eq!(
            parser.parse("  and its rest"),
            Some((Level::Log, "  and its rest".to_owned()))
        );
    }

    #[test]
    fn unformatted_lines_continue_the_line_before() {
        let mut parser = Parser::default();
        assert_eq!(
            parser.parse("thread 'main' panicked"),
            Some((Level::Log, "thread 'main' panicked".to_owned()))
        );
        parser.parse("2026-10-14T18:00:00.123456Z  INFO cell_console: ERROR first");
        assert_eq!(
            parser.parse("  second line"),
            Some((Level::Error, "  second line".to_owned()))
        );
        // A Worker logging "ERROR" text with `console.log` is indistinguishable;
        // only celld's prefix after the target counts.
        assert_eq!(
            parser.parse("ERROR not celld's"),
            Some((Level::Error, "ERROR not celld's".to_owned()))
        );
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
            logs.push("app.0", Stream::Stdout, (Level::Log, n.to_string()));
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
        // Each line is its Node's id and a full-sized message.
        let line = MAX_MESSAGE_BYTES + "app.0".len();
        let fits = MAX_BYTES / line;
        for n in 0..fits + 3 {
            let message = format!("{n:0>width$}", width = MAX_MESSAGE_BYTES);
            logs.push("app.0", Stream::Stdout, (Level::Log, message));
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
            (Level::Log, "é".repeat(MAX_MESSAGE_BYTES)),
        );
        let kept = messages(&logs);
        assert_eq!(kept[0].len(), MAX_MESSAGE_BYTES);
        assert!(kept[0].chars().all(|c| c == 'é'));
    }

    #[test]
    fn followers_get_the_backlog_then_each_new_line_once() {
        let logs = AppLogs::default();
        logs.push("app.0", Stream::Stdout, (Level::Log, "before".into()));
        let (backlog, mut live) = logs.follow();
        logs.push("app.1", Stream::Stderr, (Level::Warn, "after".into()));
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
