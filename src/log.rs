//! organismd's log lines, the forwarding of a child process's output into
//! them, and each App's recent Node output, kept for `GET /apps/{name}/logs`.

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

    /// Whether the view of `worker` shows the line: every line without a
    /// Worker, all of them, else the Worker's own and the Node's.
    pub fn shown_for(&self, worker: Option<&str>) -> bool {
        match (worker, &self.worker) {
            (None, _) | (_, None) => true,
            (Some(wanted), Some(printed)) => wanted == printed,
        }
    }
}

/// A line of a Node's output as [`Parser`] read it, before its App checks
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

/// Recovers each line's level and message from one of a Node's outputs,
/// after taking out any ANSI escape. It fails closed:
///
/// - A line celld writes below INFO is left to the journal, with its rest:
///   an App's `RUST_LOG` can raise celld's dependencies to DEBUG or TRACE,
///   where HTTP clients print request headers, such as the `Authorization`
///   carrying an App token or a storage session token.
/// - So is a line shaped like tracing output that doesn't parse as
///   celld's (a time first, a level among its first three words, or a `{`
///   first):
///   a changed format must not let what it carries through.
/// - Any other line, not in celld's format, is kept only as the rest of the
///   line before when that line was kept, taking its level, or when it
///   comes before any other line (raw stderr as a Node starts, such as a
///   panic or the allocator's warning).
#[derive(Default)]
pub struct Parser {
    last: Option<Level>,
    dropping: bool,
}

impl Parser {
    /// The line's level, message and tagged Worker, or `None` for one kept
    /// out of the App's logs. Only a Worker's console line can carry a tag.
    pub fn parse(&mut self, line: &str) -> Option<Parsed> {
        let line = without_escapes(line);
        let Some((level, message, console)) = celld_line(&line) else {
            self.dropping |= tracing_shaped(&line);
            if self.dropping {
                return None;
            }
            return Some(Parsed {
                level: self.last.unwrap_or(Level::Log),
                message: line.into_owned(),
                worker: None,
            });
        };
        self.dropping = !console && level == Level::Debug;
        if self.dropping {
            return None;
        }
        self.last = Some(level);
        if console && let Some((script, text)) = worker_tag(&message) {
            return Some(Parsed {
                level,
                worker: Some(script.to_owned()),
                message: text.to_owned(),
            });
        }
        Some(Parsed {
            level,
            message,
            worker: None,
        })
    }
}

/// `line` without ANSI escapes: CSI sequences (`ESC [` … a final byte) and
/// any other `ESC` with the byte after it.
fn without_escapes(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\x1b') {
        return line.into();
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out.into()
}

/// Whether a line celld's format doesn't read is still shaped like a
/// tracing line, whose rest may be anything: structured output, a time
/// first (a word starting the line with a digit and holding a `:`), or a
/// level among its first three words. An indented line, such as a
/// backtrace frame's `  0: …`, is not.
fn tracing_shaped(line: &str) -> bool {
    const LEVELS: [&str; 5] = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"];
    let first = line.split(char::is_whitespace).next().unwrap_or_default();
    line.trim_start().starts_with('{')
        || (first.starts_with(|c: char| c.is_ascii_digit()) && first.contains(':'))
        || (line.split_whitespace().take(3)).any(|word| LEVELS.contains(&word))
}

/// A line celld's tracing wrote, `<timestamp> <LEVEL> <target>: <message>`:
/// a Worker's console line (target `cell_console`, at INFO) as its
/// message with its level recovered from the `ERROR `/`WARN ` prefix celld
/// gives it, any other as `<target>: <message>` at its tracing level; and
/// whether it was a Worker's.
pub(crate) fn celld_line(line: &str) -> Option<(Level, String, bool)> {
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
    // celld writes a Worker's console output at INFO with the target first:
    // it opens no tracing span, so nothing comes before it. A target found
    // anywhere else is text, such as a request header a TRACE line dumps.
    let console = (level == Level::Info)
        .then(|| rest.strip_prefix("cell_console:"))
        .flatten();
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
    /// is a Node line (ADR 0018).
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

    /// A line no Worker claims, as the parser keeps it.
    fn untagged(level: Level, message: &str) -> Option<Parsed> {
        Some(node_line(level, message))
    }

    fn node_line(level: Level, message: impl Into<String>) -> Parsed {
        Parsed {
            level,
            message: message.into(),
            worker: None,
        }
    }

    fn tagged(level: Level, worker: &str, message: &str) -> Option<Parsed> {
        Some(Parsed {
            level,
            message: message.to_owned(),
            worker: Some(worker.to_owned()),
        })
    }

    #[test]
    fn a_workers_tag_names_it_and_leaves_the_message() {
        let mut parser = Parser::default();
        let cases = [
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: [organism:shop-api] hello",
                tagged(Level::Log, "shop-api", "hello"),
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: ERROR [organism:shop-api] it broke",
                tagged(Level::Error, "shop-api", "it broke"),
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: WARN [organism:a] careful",
                tagged(Level::Warn, "a", "careful"),
            ),
            // An empty message, or the empty last line of one, is a tag alone.
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: [organism:shop] ",
                tagged(Level::Log, "shop", ""),
            ),
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: [organism:shop]",
                tagged(Level::Log, "shop", ""),
            ),
            // Only the first `]` ends the tag; the text may hold more.
            (
                "2026-10-14T18:00:00.123456Z  INFO cell_console: [organism:shop] [organism:other] x",
                tagged(Level::Log, "shop", "[organism:other] x"),
            ),
        ];
        for (line, parsed) in cases {
            assert_eq!(parser.parse(line), parsed, "{line}");
        }
    }

    #[test]
    fn text_that_isnt_a_workers_tag_stays_a_node_line() {
        let mut parser = Parser::default();
        let long = "a".repeat(64);
        let not_tags = [
            "[organism:Shop] upper case".to_owned(),
            "[organism:-shop] leading dash".to_owned(),
            "[organism:shop-] trailing dash".to_owned(),
            "[organism:] empty".to_owned(),
            "[organism:shop api] a space".to_owned(),
            "[organism:shop]no space".to_owned(),
            "[organism:shop unclosed".to_owned(),
            format!("[organism:{long}] too long"),
            " [organism:shop] not first".to_owned(),
        ];
        for text in not_tags {
            let line = format!("2026-10-14T18:00:00.123456Z  INFO cell_console: {text}");
            assert_eq!(parser.parse(&line), untagged(Level::Log, &text), "{line}");
        }
        // celld's own lines and raw output are never a Worker's.
        assert_eq!(
            parser.parse("2026-10-14T18:00:00.123456Z  WARN celld: [organism:shop] spoof"),
            untagged(Level::Warn, "celld: [organism:shop] spoof")
        );
        assert_eq!(
            parser.parse("[organism:shop] written straight to stdout"),
            untagged(Level::Warn, "[organism:shop] written straight to stdout")
        );
        let longest = "a".repeat(63);
        assert_eq!(
            parser.parse(&format!(
                "2026-10-14T18:00:00.123456Z  INFO cell_console: [organism:{longest}] ok"
            )),
            tagged(Level::Log, &longest, "ok")
        );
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
    fn a_tag_naming_no_worker_of_the_app_is_a_node_line() {
        let logs = AppLogs::default();
        logs.set_scripts(["shop".to_owned(), "shop-api".to_owned()]);
        let mut parser = Parser::default();
        for text in ["[organism:shop-api] mine", "[organism:blog] not ours"] {
            let parsed = parser
                .parse(&format!(
                    "2026-10-14T18:00:00.123456Z  INFO cell_console: {text}"
                ))
                .unwrap();
            logs.push("app.0", Stream::Stdout, parsed);
        }
        let kept = logs.follow().0;
        assert_eq!(
            (kept[0].worker.as_deref(), kept[0].message.as_str()),
            (Some("shop-api"), "mine")
        );
        assert_eq!(
            (kept[1].worker.as_deref(), kept[1].message.as_str()),
            (None, "[organism:blog] not ours")
        );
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
            assert_eq!(parser.parse(line), untagged(level, message), "{line}");
        }
    }

    #[test]
    fn only_celld_s_console_target_at_info_is_a_workers_line() {
        // A Worker controls its outgoing headers, so a TRACE line dumping
        // them can hold the console target's text, and an App token too.
        let mut parser = Parser::default();
        let dropped = [
            "2026-10-14T18:00:00.123456Z TRACE hyper::proto::h1::role: x-spoof: cell_console: [organism:shop] hi authorization: Bearer 0123456789abcdef.secret",
            "    authorization: Bearer 0123456789abcdef.secret",
            "2026-10-14T18:00:00.123456Z DEBUG cell_console: not at INFO",
        ];
        for line in dropped {
            assert_eq!(parser.parse(line), None, "{line}");
        }
        // At INFO or above the text is kept, but only as celld's own line,
        // with no Worker and no level read from it.
        assert_eq!(
            parser.parse(
                "2026-10-14T18:00:00.123456Z  INFO object_store: key x: cell_console: ERROR [organism:shop] no"
            ),
            untagged(
                Level::Info,
                "object_store: key x: cell_console: ERROR [organism:shop] no"
            )
        );
        assert_eq!(
            parser.parse("2026-10-14T18:00:00.123456Z  WARN cell_console: [organism:shop] at WARN"),
            untagged(Level::Warn, "cell_console: [organism:shop] at WARN")
        );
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
            untagged(Level::Log, "back")
        );
        assert_eq!(
            parser.parse("  and its rest"),
            untagged(Level::Log, "  and its rest")
        );
    }

    #[test]
    fn unformatted_lines_continue_the_line_before() {
        let mut parser = Parser::default();
        assert_eq!(
            parser.parse("thread 'main' panicked"),
            untagged(Level::Log, "thread 'main' panicked")
        );
        parser.parse("2026-10-14T18:00:00.123456Z  INFO cell_console: ERROR first");
        assert_eq!(
            parser.parse("  second line"),
            untagged(Level::Error, "  second line")
        );
    }

    #[test]
    fn output_before_any_line_is_kept_and_continues_only_a_kept_line() {
        // Raw stderr at the start, such as a panic or the allocator's
        // warning, is kept, and so is what follows it.
        let mut parser = Parser::default();
        for line in [
            "<jemalloc>: option background_thread",
            "thread 'main' panicked",
            "   0: celld::main",
        ] {
            assert_eq!(parser.parse(line), untagged(Level::Log, line), "{line}");
        }
        // After a dropped line nothing unformatted is kept, until celld
        // writes a line it may.
        parser.parse("2026-10-14T18:00:00.123456Z DEBUG celld::js: compiled");
        for line in ["  more", "thread 'main' panicked", "{\"note\": 1}"] {
            assert_eq!(parser.parse(line), None, "{line}");
        }
        parser.parse("2026-10-14T18:00:00.123456Z  INFO cell_console: back");
        assert_eq!(parser.parse("  more"), untagged(Level::Log, "  more"));
    }

    #[test]
    fn a_line_shaped_like_tracing_that_doesnt_parse_is_dropped_with_its_rest() {
        // A changed format, another timestamp, structured output, or text
        // naming a level up front: none is read, and what follows is
        // dropped too.
        let shaped = [
            "14:00:00.123  INFO cell_console: another timestamp",
            "TRACE hyper::proto: no timestamp, authorization: Bearer secret",
            "2026-10-14T18:00:00Z VERBOSE celld: an unknown level",
            "{\"level\":\"TRACE\",\"fields\":{\"authorization\":\"Bearer secret\"}}",
            "ERROR not celld's",
        ];
        for line in shaped {
            let mut parser = Parser::default();
            parser.parse("2026-10-14T18:00:00.123456Z  INFO cell_console: kept");
            assert_eq!(parser.parse(line), None, "{line}");
            assert_eq!(
                parser.parse("    authorization: Bearer secret"),
                None,
                "after {line}"
            );
        }
    }

    #[test]
    fn colour_codes_are_read_through() {
        let mut parser = Parser::default();
        let dropped = [
            "\x1b[2m2026-10-14T18:00:00.123456Z\x1b[0m \x1b[35mTRACE\x1b[0m \x1b[2mhyper::proto::h1::role\x1b[0m\x1b[2m:\x1b[0m authorization: Bearer 0123456789abcdef.secret",
            "    \x1b[3mx-amz-security-token\x1b[0m: FwoGZXIvYXdzEJr",
            "\x1b[1m}\x1b[0m",
        ];
        for line in dropped {
            assert_eq!(parser.parse(line), None, "{line:?}");
        }
        assert_eq!(
            parser.parse(
                "\x1b[2m2026-10-14T18:00:00.123456Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mcell_console\x1b[0m\x1b[2m:\x1b[0m \x1b[31mERROR\x1b[0m red"
            ),
            untagged(Level::Error, "red")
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
            logs.push(
                "app.0",
                Stream::Stdout,
                node_line(Level::Log, n.to_string()),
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
        // Each line is its Node's id and a full-sized message.
        let line = MAX_MESSAGE_BYTES + "app.0".len();
        let fits = MAX_BYTES / line;
        for n in 0..fits + 3 {
            let message = format!("{n:0>width$}", width = MAX_MESSAGE_BYTES);
            logs.push("app.0", Stream::Stdout, node_line(Level::Log, message));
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
            node_line(Level::Log, "é".repeat(MAX_MESSAGE_BYTES)),
        );
        let kept = messages(&logs);
        assert_eq!(kept[0].len(), MAX_MESSAGE_BYTES);
        assert!(kept[0].chars().all(|c| c == 'é'));
    }

    #[test]
    fn followers_get_the_backlog_then_each_new_line_once() {
        let logs = AppLogs::default();
        logs.push("app.0", Stream::Stdout, node_line(Level::Log, "before"));
        let (backlog, mut live) = logs.follow();
        logs.push("app.1", Stream::Stderr, node_line(Level::Warn, "after"));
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
