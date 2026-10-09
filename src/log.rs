//! organismd's log lines, and the forwarding of a child process's output
//! into them.

use std::io::Write as _;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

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
