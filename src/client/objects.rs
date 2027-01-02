//! Copies of an App's Durable Objects, over organismd's socket or TCP API.

mod import;

pub(super) use import::{quoted, read_names};

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use clap::Subcommand;
use hyper::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tempfile::NamedTempFile;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::Instant;

use super::apps::app_path;
use super::connection::{Connection, Failure, Reply};
use crate::metrics::is_unprintable;
use crate::objects::{self, End, FORMAT, Header, Kind, Lines, ObjectEnd, Piece, Tally};

/// The limit unless `--timeout-seconds` is given.
pub const TIMEOUT_SECONDS: u64 = 60;

/// How often progress is shown, unless its phase changes.
const PROGRESS: Duration = Duration::from_secs(5);

/// The most bytes read of a file's first line, and of an answer that is an error.
const MAX_HELD: usize = 64 * 1024;

#[derive(Subcommand)]
pub enum Command {
    /// Copy every object of a class to a new file.
    ///
    /// organismd stops the App while it copies them, then starts it again.
    /// The file holds each object's tables, keys and alarm, as lines of JSON.
    Export {
        /// The Durable Object class's name.
        class: String,
        /// The file to create, which must not exist.
        #[arg(long)]
        out: PathBuf,
        /// The Worker whose class it is, if several have one of this name.
        #[arg(long)]
        worker: Option<String>,
    },
    /// Write the objects of an exported file into a class.
    ///
    /// The file is checked first. Then organismd stops the App while it writes
    /// the objects, and starts it again. Before the first write, whatever can't
    /// be imported is refused, and stopping this command cancels the import.
    /// From then on organismd finishes it even without this command.
    ///
    /// An import that fails after the first write leaves the App stopped, until
    /// the same import is run again or `discard` is.
    Import(import::Args),
    /// Give up an import that failed halfway, so that its App starts again.
    ///
    /// Empties the object that was only partly written. The objects that were
    /// written whole stay, and no replaced data comes back.
    Discard,
}

/// `socket` and `timeout_seconds` are the options, which a command to run next has to give as well.
pub async fn run(
    connection: Connection,
    socket: Option<&Path>,
    timeout_seconds: u64,
    app: &str,
    command: Command,
) -> anyhow::Result<()> {
    // Caught before there is a temporary file, so that it is always removed.
    let interrupted = interrupted();
    let target = import::Target {
        connection: &connection,
        socket,
        timeout_seconds,
        app,
    };
    let result = match command {
        Command::Export { class, out, worker } => tokio::select! {
            result = export(&connection, app, &class, &out, worker.as_deref()) => result,
            () = interrupted => Err(anyhow!("interrupted, so no file was written; {}", check(app))),
        },
        Command::Import(args) => import::import(target, &args, interrupted).await,
        Command::Discard => import::discard(target, interrupted).await,
    };
    // organismd's words, and bytes of its answer, are in many of these.
    result.map_err(|error| anyhow!(printable(&format!("{error:#}"))))
}

async fn export(
    connection: &Connection,
    app: &str,
    class: &str,
    out: &Path,
    worker: Option<&str>,
) -> anyhow::Result<()> {
    let output = Output::new(out)?;
    let encoded = |value| utf8_percent_encode(value, NON_ALPHANUMERIC);
    let mut path = format!(
        "{}/durable-objects/{}/export",
        app_path(app),
        encoded(class)
    );
    if let Some(worker) = worker {
        path.push_str(&format!("?worker={}", encoded(worker)));
    }
    eprintln!("organismd: {connection}");
    eprintln!("App {app} will be down while its {class} objects are copied.");
    let mut reply = match connection.stream(Method::POST, &path, None).await {
        Ok(reply) => reply,
        Err(error @ Failure::NotSent(_)) => return Err(error.into()),
        Err(error @ Failure::Unanswered(_)) => bail!("{error}; {}", check(app)),
    };
    if !reply.status.is_success() {
        let body = error_body(&mut reply).await;
        return Err(super::answered(reply.status, &body));
    }

    let mut received = Received::new(output);
    let done = received.read(&mut reply).await;
    if let Some(reason) = received.error {
        match done {
            Ok(done) => bail!("{reason}; {}", done.app_state(app)),
            Err(_) => bail!("{reason}; {}", check(app)),
        }
    }
    let done = done.map_err(|error| anyhow!("{error:#}; {}", check(app)))?;
    let Some(end) = received.end else {
        bail!(
            "organismd finished without the end of the file; {}",
            done.app_state(app)
        );
    };
    // Nothing from here on waits, so an interrupt can't come between the
    // file's name and this command's answer.
    let file =
        (received.output.keep()).map_err(|error| anyhow!("{error:#}; {}", done.app_state(app)))?;
    let file = file.display();
    if !done.started {
        bail!("{file} holds the whole export, but {}", done.app_state(app));
    }
    println!(
        "Exported {} {class} objects of App {app} to {file}",
        end.objects
    );
    Ok(())
}

/// Resolves on SIGINT, SIGTERM or the terminal's closing. Once this was called, none of them
/// ends the process.
pub(super) fn interrupted() -> impl Future<Output = ()> {
    let (stopped, hung_up) = (crate::daemon::shutdown_requested(), hung_up());
    async {
        tokio::select! {
            () = stopped => {}
            () = hung_up => {}
        }
    }
}

/// Resolves when the terminal closes, unless that is ignored, as under nohup.
fn hung_up() -> impl Future<Output = ()> {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: a null new action changes nothing, and all zeroes is a valid `sigaction`.
    let ignored = unsafe {
        libc::sigaction(libc::SIGHUP, std::ptr::null(), action.as_mut_ptr());
        action.assume_init().sa_sigaction == libc::SIG_IGN
    };
    let hangup = (!ignored).then(|| signal(SignalKind::hangup()).expect("handle SIGHUP"));
    async move {
        match hangup {
            Some(mut hangup) => _ = hangup.recv().await,
            None => std::future::pending().await,
        }
    }
}

/// What to do when this command can't tell whether the App runs.
fn check(app: &str) -> String {
    format!("check `organismctl app show {app}`")
}

/// As much of an error's body as is shown.
async fn error_body(reply: &mut Reply) -> Vec<u8> {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = reply.chunk().await {
        body.extend(&chunk[..chunk.len().min(MAX_HELD - body.len())]);
        if body.len() == MAX_HELD {
            break;
        }
    }
    body
}

/// `text` without what a terminal would act on.
pub(super) fn printable(text: &str) -> String {
    text.replace(is_unprintable, "\u{fffd}")
}

/// A line of the answer that is no part of the file.
#[derive(Deserialize)]
#[serde(tag = "control", rename_all = "camelCase")]
enum Control {
    Progress {
        phase: String,
        objects: u64,
        bytes: u64,
    },
    /// Why there is no export. `Done` follows.
    Error {
        message: String,
    },
    Done(Done),
}

/// The last line of the answer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Done {
    started: bool,
    #[serde(default)]
    start_error: Option<String>,
    /// Why the App stays stopped after an import that began writing.
    #[serde(default)]
    held: Option<String>,
}

impl Done {
    fn app_state(&self, app: &str) -> String {
        match (self.started, &self.start_error) {
            (true, _) => format!("App {app} runs again"),
            (false, None) => format!("App {app} is still being started; {}", check(app)),
            (false, Some(error)) => {
                format!("App {app} is still being started ({error}); {}", check(app))
            }
        }
    }
}

/// The answer, as far as it was read.
struct Received {
    output: Output,
    tally: Tally,
    /// The first line, until all of it is read.
    first: Vec<u8>,
    header: Option<Header>,
    end: Option<End>,
    error: Option<String>,
    shown: Shown,
}

impl Received {
    fn new(output: Output) -> Self {
        Self {
            output,
            tally: Tally::default(),
            first: Vec::new(),
            header: None,
            end: None,
            error: None,
            shown: Shown::default(),
        }
    }

    /// Reads up to the `done` line.
    async fn read(&mut self, reply: &mut Reply) -> anyhow::Result<Done> {
        let mut lines = Lines::default();
        while let Some(chunk) = reply.chunk().await? {
            let mut chunk = &chunk[..];
            while let Some(piece) = lines.next(&mut chunk)? {
                if let Some(done) = self.take(piece)? {
                    return Ok(done);
                }
            }
        }
        bail!("the connection ended before the export did");
    }

    fn take(&mut self, piece: Piece) -> anyhow::Result<Option<Done>> {
        match piece {
            Piece::Bytes(bytes) => {
                self.write(bytes)?;
                if self.header.is_none() {
                    self.read_header(bytes)?;
                }
            }
            Piece::Record(Kind::Control, line) => match objects::parse(line)? {
                Control::Progress {
                    phase,
                    objects,
                    bytes,
                } => self.show(phase, objects, bytes),
                Control::Error { message } => self.error = Some(message),
                Control::Done(done) => return Ok(Some(done)),
            },
            Piece::Record(Kind::End, line) => self.finish(line)?,
            Piece::Record(_, line) => {
                self.write(line)?;
                let object: ObjectEnd = objects::parse(line)?;
                self.tally.object(&object);
            }
        }
        Ok(None)
    }

    fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        if self.end.is_some() {
            bail!("the export goes on after its end");
        }
        self.tally.bytes(bytes);
        self.output.write(bytes)
    }

    fn read_header(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        self.first.extend(bytes);
        if self.first.len() > MAX_HELD {
            bail!("the export's first line is over {MAX_HELD} bytes");
        }
        if !self.first.ends_with(b"\n") {
            return Ok(());
        }
        let line = std::mem::take(&mut self.first);
        // Another format's header may have other fields.
        let Format { format } = objects::parse(&line)?;
        if format != FORMAT {
            bail!("the export has format {format}, and this organismctl reads only {FORMAT}");
        }
        self.header = Some(objects::parse(&line)?);
        Ok(())
    }

    /// Checks the whole file against its last line, then writes that.
    fn finish(&mut self, line: &[u8]) -> anyhow::Result<()> {
        let Some(header) = &self.header else {
            bail!("the export has no header");
        };
        if self.end.is_some() {
            bail!("the export goes on after its end");
        }
        let end: End = objects::parse(line)?;
        let read = std::mem::take(&mut self.tally).end();
        let counts = |end: &End| (end.objects, end.rows, end.keys);
        if counts(&end) != counts(&read) || header.objects != read.objects {
            bail!(
                "the export is damaged: it holds {} objects, {} rows and {} keys, but says {}, {} \
                 and {}, and {} objects in its header",
                read.objects,
                read.rows,
                read.keys,
                end.objects,
                end.rows,
                end.keys,
                header.objects
            );
        }
        if end.sha256 != read.sha256 {
            bail!("the export is damaged: its bytes don't match its digest");
        }
        self.output.write(line)?;
        self.end = Some(end);
        Ok(())
    }

    fn show(&mut self, phase: String, objects: u64, bytes: u64) {
        if self.shown.is_due(&phase) {
            let size = super::mebibytes(bytes);
            eprintln!("{}: {objects} objects, {size}", printable(&phase));
        }
    }
}

/// The phase whose progress was last shown, and when.
#[derive(Default)]
pub(super) struct Shown(Option<(String, Instant)>);

impl Shown {
    /// Whether to show progress now, which then counts as shown.
    pub(super) fn is_due(&mut self, phase: &str) -> bool {
        let recent = |(shown, at): &(String, Instant)| shown == phase && at.elapsed() < PROGRESS;
        let due = !self.0.as_ref().is_some_and(recent);
        if due {
            self.0 = Some((phase.to_owned(), Instant::now()));
        }
        due
    }
}

/// A new file, which has no name of its own until all of it is stored. It is
/// removed when dropped before that.
pub(super) struct Output {
    path: PathBuf,
    directory: File,
    file: BufWriter<NamedTempFile>,
}

impl Output {
    /// Refuses a `path` that something has, a dangling symlink included.
    pub(super) fn new(path: &Path) -> anyhow::Result<Self> {
        // `file_name` passes over a slash or `/.` at the end, which name a directory.
        let written = path.as_os_str().as_encoded_bytes();
        let name = (path.file_name())
            .filter(|name| written.ends_with(name.as_encoded_bytes()))
            .with_context(|| format!("--out {} doesn't name a file", path.display()))?;
        let parent = (path.parent())
            .filter(|parent| *parent != OsStr::new(""))
            .unwrap_or(Path::new("."));
        let path = parent.join(name);
        match path.symlink_metadata() {
            Ok(_) => bail!("{} already exists; name a new file", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("look up {}", path.display())),
        }
        let directory = File::open(parent).with_context(|| format!("open {}", parent.display()))?;
        // Of mode 0600, as the objects may hold secrets.
        let file = NamedTempFile::new_in(parent)
            .with_context(|| format!("create a file in {}", parent.display()))?;
        Ok(Self {
            path,
            directory,
            file: BufWriter::new(file),
        })
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        (self.file.write_all(bytes)).with_context(|| format!("write {}", self.path.display()))
    }

    /// What was written so far, to be read from its start.
    pub(super) fn reader(&mut self) -> anyhow::Result<File> {
        let read = (self.file.flush()).and_then(|()| self.file.get_ref().reopen());
        read.with_context(|| format!("read back {}", self.path.display()))
    }

    /// Stores the file and gives it its name, unless something took that
    /// meanwhile.
    pub(super) fn keep(self) -> anyhow::Result<PathBuf> {
        let Self {
            path,
            directory,
            file,
        } = self;
        let shown = path.display();
        let file = (file.into_inner())
            .map_err(io::IntoInnerError::into_error)
            .with_context(|| format!("write {shown}"))?;
        (file.as_file().sync_all()).with_context(|| format!("store {shown}"))?;
        if let Err(failed) = file.persist_noclobber(&path) {
            if failed.error.kind() == io::ErrorKind::AlreadyExists {
                bail!("{shown} appeared meanwhile and was left as it is; the export is lost");
            }
            return Err(failed.error).with_context(|| format!("name {shown}"));
        }
        (directory.sync_all())
            .with_context(|| format!("{shown} is complete, but storing its name failed"))?;
        Ok(path)
    }
}
