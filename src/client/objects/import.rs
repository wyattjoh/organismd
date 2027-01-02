//! Imports of an exported file, and giving up one that failed.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader, Read as _, Seek as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, anyhow, bail};
use axum::body::Body;
use bytes::{Buf as _, Bytes, BytesMut};
use hyper::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;

use super::super::apps::app_path;
use super::super::connection::{Connection, Failure, Reply};
use super::super::{answered, mebibytes};
use super::{Done, MAX_HELD, Shown, TIMEOUT_SECONDS, check, error_body, printable};
use crate::objects::{self, Kind, Lines, Piece};

/// The most bytes of a names file, which is held in memory.
const MAX_NAMES: u64 = 256 << 20;

/// After how long without a word one of organismd's may have been lost.
const OVERDUE: Duration = Duration::from_secs(15);

/// How much of the file is read at a time.
const CHUNK: u64 = 256 * 1024;

#[derive(clap::Args)]
pub struct Args {
    /// The Durable Object class's name.
    class: String,
    /// The file to import, which `export` wrote.
    file: PathBuf,
    /// The Worker whose class it is, if several have one of this name.
    #[arg(long)]
    worker: Option<String>,
    /// A file with the objects' names, one on each line.
    ///
    /// An object made with `idFromName` has another ID in another App or
    /// Organism, which only its name leads to. A line that starts with a double
    /// quote is a JSON string, for a name that holds a newline or starts with a
    /// quote itself. Empty lines are skipped.
    #[arg(long, value_name = "FILE")]
    names: Option<PathBuf>,
    /// Leave out the objects that --names doesn't name, rather than refuse.
    #[arg(long, requires = "names")]
    skip_unnamed: bool,
    /// Overwrite objects that hold data, which can't be brought back.
    #[arg(long)]
    replace: bool,
    /// Report what the import would do, and change nothing.
    ///
    /// Sends the whole file, while the App keeps serving. Fails if the import
    /// would be refused, or may be because objects seem to hold data.
    #[arg(long)]
    check: bool,
}

/// The App, and where it is.
pub struct Target<'a> {
    pub connection: &'a Connection,
    pub socket: Option<&'a Path>,
    pub timeout_seconds: u64,
    pub app: &'a str,
}

impl Target<'_> {
    /// A `do` command on the App, to be pasted into a shell.
    fn command(&self, rest: impl IntoIterator<Item = String>) -> String {
        let mut words = vec!["organismctl".into(), "do".into()];
        if let Some(socket) = self.socket {
            words.extend(["--socket".into(), quoted_path(socket)]);
        }
        if self.timeout_seconds != TIMEOUT_SECONDS {
            let seconds = self.timeout_seconds.to_string();
            words.extend(["--timeout-seconds".into(), seconds]);
        }
        words.push(quoted(OsStr::new(self.app)));
        words.extend(rest);
        words.join(" ")
    }

    fn discard(&self) -> String {
        self.command(["discard".into()])
    }
}

impl Args {
    fn again(&self, target: &Target) -> String {
        let mut rest = vec![
            "import".into(),
            quoted(OsStr::new(&self.class)),
            quoted_path(&self.file),
        ];
        if let Some(worker) = &self.worker {
            rest.push(format!("--worker={}", quoted(OsStr::new(worker))));
        }
        if let Some(names) = &self.names {
            rest.extend(["--names".into(), quoted_path(names)]);
        }
        let flags = [
            ("--skip-unnamed", self.skip_unnamed),
            ("--replace", self.replace),
        ];
        let given = flags.iter().filter(|(_, on)| *on);
        rest.extend(given.map(|(flag, _)| flag.to_string()));
        target.command(rest)
    }

    fn path(&self, app: &str) -> String {
        let encoded = |value| utf8_percent_encode(value, NON_ALPHANUMERIC);
        let worker = self.worker.as_ref();
        let mut query: Vec<String> = (worker.iter())
            .map(|worker| format!("worker={}", encoded(worker)))
            .collect();
        let flags = [
            ("names", self.names.is_some()),
            ("replace", self.replace),
            ("skipUnnamed", self.skip_unnamed),
            ("check", self.check),
        ];
        let given = flags.iter().filter(|(_, on)| *on);
        query.extend(given.map(|(flag, _)| format!("{flag}=true")));
        let mark = if query.is_empty() { "" } else { "?" };
        format!(
            "{}/durable-objects/{}/import{mark}{}",
            app_path(app),
            encoded(&self.class),
            query.join("&")
        )
    }
}

/// `word` as a shell reads it back.
pub(in crate::client) fn quoted(word: &OsStr) -> String {
    let word = word.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.into_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The same for a path, which must not read as an option.
fn quoted_path(path: &Path) -> String {
    if path.as_os_str().as_encoded_bytes().starts_with(b"-") {
        return quoted(Path::new(".").join(path).as_os_str());
    }
    quoted(path.as_os_str())
}

pub async fn import(
    target: Target<'_>,
    args: &Args,
    interrupted: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let mut seen = Seen {
        check: args.check,
        sent: Arc::default(),
        heard: None,
        writing: false,
        imported: None,
        refused: 0,
        error: None,
        may_hold_data: None,
    };
    tokio::select! {
        result = send(&target, args, &mut seen) => result,
        () = interrupted => Err(anyhow!("interrupted; {}", seen.left(target.app, Left::Interrupted))),
    }
}

/// How this command and organismd parted before the last line of the answer.
#[derive(Clone, Copy, PartialEq)]
enum Left {
    Interrupted,
    /// The answer ended properly, so every line of it was read.
    Ended,
    /// Lines may have been missed, as after a reset.
    Lost,
}

/// What is known of the import so far.
struct Seen {
    check: bool,
    /// Whether organismd may have the whole file. Before that it does nothing.
    sent: Arc<AtomicBool>,
    /// When organismd last said anything.
    heard: Option<Instant>,
    /// Whether objects may have been written.
    writing: bool,
    /// How many objects were written, and how many left out.
    imported: Option<(u64, u64)>,
    refused: u64,
    error: Option<String>,
    may_hold_data: Option<u64>,
}

impl Seen {
    /// What becomes of the import without this command.
    fn left(&self, app: &str, left: Left) -> String {
        // Before this command's own reason, as it was there first.
        let reported = (self.error.as_ref())
            .map(|error| format!("organismd reported: {error}; "))
            .unwrap_or_default();
        if self.check || !self.sent.load(Ordering::Relaxed) {
            return format!("{reported}nothing was written, and App {app} was left as it is");
        }
        let check = format!(
            "{}, and run the same import again if the App is held",
            check(app)
        );
        if self.writing && self.error.is_some() {
            return format!("{reported}{check}");
        }
        if self.writing {
            // It says so before it has recorded that it writes, and looks for this command once
            // more after that.
            return format!(
                "organismd finishes the import without this command, unless it had not yet begun \
                 to write; {check}"
            );
        }
        // organismd says something every five seconds, so the line that it writes may be overdue.
        let recent = self.heard.is_some_and(|heard| heard.elapsed() < OVERDUE);
        if left == Left::Lost || !recent {
            return format!("{reported}it isn't known whether objects were written; {check}");
        }
        if left == Left::Interrupted {
            // The line that it writes may be on its way.
            return format!(
                "{reported}organismd cancels the import, and App {app} starts again, unless it had \
                 just begun to write or an earlier import holds the App; {check}"
            );
        }
        // This command can't tell whether it repeats an import that failed.
        format!(
            "{reported}nothing was written; App {app} starts again, unless an earlier import holds \
             it; {check}"
        )
    }
}

async fn send(target: &Target<'_>, args: &Args, seen: &mut Seen) -> anyhow::Result<()> {
    let Target {
        connection, app, ..
    } = target;
    let class = &args.class;
    let names = match &args.names {
        Some(path) => control_lines(path)?,
        None => Vec::new(),
    };
    let source = Source::open(&args.file)?;
    eprintln!("Checking {}", printable(&source.path));
    let source = source.checked().await?;
    eprintln!("organismd: {connection}");
    if !args.check {
        eprintln!("App {app} will be down while its {class} objects are written.");
        if args.replace {
            eprintln!(
                "The data of every object that is replaced is gone, and can't be brought back."
            );
        }
    }
    let body = source.body(names, seen.sent.clone())?;
    let path = args.path(app);
    let mut reply = match connection.stream(Method::POST, &path, Some(body)).await {
        Ok(reply) => reply,
        Err(error @ Failure::NotSent(_)) => return Err(error.into()),
        Err(error) => bail!("{error}; {}", seen.left(app, Left::Lost)),
    };
    if !reply.status.is_success() {
        let body = error_body(&mut reply).await;
        return Err(answered(reply.status, &body));
    }
    seen.heard = Some(Instant::now());

    let mut words = Words::new(reply);
    let done = loop {
        match words.next().await {
            Ok(Word::Done(done)) => break done,
            Ok(word) => {
                seen.heard = Some(Instant::now());
                seen.take(word, app, args)?;
            }
            Err((reason, left)) => bail!("{reason}; {}", seen.left(app, left)),
        }
    };
    seen.finish(target, args, &done)
}

impl Seen {
    fn take(&mut self, word: Word, app: &str, args: &Args) -> anyhow::Result<()> {
        match word {
            Word::Progress(progress) => self.writing |= progress.phase == "writing",
            Word::Plan(plan) => {
                self.may_hold_data = Some(plan.may_hold_data);
                plan.show(app, args);
            }
            Word::Refusal(refusal) => {
                self.refused += 1;
                eprintln!("{}", printable(&refusal.to_string()));
            }
            Word::Error { message } => {
                if let Some(earlier) = self.error.replace(message) {
                    eprintln!("{}", printable(&earlier));
                }
            }
            Word::Imported { objects, skipped } => self.imported = Some((objects, skipped)),
            Word::Discarded { .. } => bail!("organismd answered for another command"),
            Word::Done(_) => unreachable!("taken by the caller"),
        }
        Ok(())
    }

    fn finish(&self, target: &Target, args: &Args, done: &Done) -> anyhow::Result<()> {
        let app = target.app;
        let refused = (self.refused > 0).then(|| match self.refused {
            1 => "refused for the reason above".to_string(),
            count => format!("refused for the {count} reasons above"),
        });
        if args.check {
            if let Some(reason) = self.error.as_ref().or(refused.as_ref()) {
                bail!("the import would fail: {reason}");
            }
            return match self.may_hold_data {
                None => bail!("organismd finished without saying what it checked"),
                Some(objects) if objects > 0 && !args.replace => bail!(
                    "the import is refused if any of those objects holds data, unless it has \
                     --replace"
                ),
                Some(_) => Ok(()),
            };
        }
        if let Some(held) = &done.held {
            bail!(
                "{}. Run the same import again (`{}`) or give it up (`{}`)",
                stays_stopped(app, held, self.error.as_deref()),
                args.again(target),
                target.discard()
            );
        }
        let class = &args.class;
        if let Some((objects, skipped)) = self.imported {
            if let Some(error) = &self.error {
                eprintln!("{}", printable(error));
            }
            if !done.started {
                let state = done.app_state(app);
                bail!("all {objects} {class} objects were imported, but {state}");
            }
            let skipped = match skipped {
                0 => String::new(),
                skipped => format!(", and left out {skipped} without a name"),
            };
            println!("Imported {objects} {class} objects into App {app}{skipped}");
            return Ok(());
        }
        let state = done.app_state(app);
        match self.error.as_ref().or(refused.as_ref()) {
            Some(reason) if self.writing => bail!("{reason}; {state}"),
            Some(reason) => bail!("{reason}; nothing was written; {state}"),
            None => bail!("organismd finished without saying that it imported anything; {state}"),
        }
    }
}

fn stays_stopped(app: &str, held: &str, error: Option<&str>) -> String {
    // organismd's reason for it usually holds the error.
    let error = error.filter(|error| !held.contains(error));
    let error = error.map_or(String::new(), |error| format!("{error}; "));
    format!(
        "{error}App {app} stays stopped: {}",
        held.trim_end_matches('.')
    )
}

pub async fn discard(
    target: Target<'_>,
    interrupted: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let app = target.app;
    let mut reported = None;
    tokio::select! {
        result = send_discard(&target, &mut reported) => result,
        () = interrupted => Err(anyhow!("interrupted; {}", discarding(app, reported.as_deref()))),
    }
}

/// What is known of a discard that was cut, after which organismd had `reported` an error.
fn discarding(app: &str, reported: Option<&str>) -> String {
    let reported = reported.map(|error| format!("organismd reported: {error}; "));
    format!(
        "{}{}, and discard again if the App is held",
        reported.unwrap_or_default(),
        check(app)
    )
}

async fn send_discard(target: &Target<'_>, error: &mut Option<String>) -> anyhow::Result<()> {
    let Target {
        connection, app, ..
    } = target;
    eprintln!("organismd: {connection}");
    let path = format!("{}/durable-objects/discard", app_path(app));
    let mut reply = match connection.stream(Method::POST, &path, None).await {
        Ok(reply) => reply,
        Err(error @ Failure::NotSent(_)) => return Err(error.into()),
        Err(failure) => bail!("{failure}; {}", discarding(app, None)),
    };
    if !reply.status.is_success() {
        let body = error_body(&mut reply).await;
        return Err(answered(reply.status, &body));
    }
    let mut words = Words::new(reply);
    let mut discarded = None;
    let done = loop {
        match words.next().await {
            Ok(Word::Progress(_)) => {}
            Ok(Word::Error { message }) => {
                if let Some(earlier) = error.replace(message) {
                    eprintln!("{}", printable(&earlier));
                }
            }
            Ok(Word::Discarded { emptied, whole }) => discarded = Some((emptied, whole)),
            Ok(Word::Done(done)) => break done,
            Ok(_) => bail!(
                "organismd answered for another command; {}",
                discarding(app, error.as_deref())
            ),
            Err((reason, _)) => bail!("{reason}; {}", discarding(app, error.as_deref())),
        }
    };
    if let Some(held) = &done.held {
        bail!(
            "{}. Run `{}` again, or the same import",
            stays_stopped(app, held, error.as_deref()),
            target.discard()
        );
    }
    let state = done.app_state(app);
    if let Some(error) = error {
        bail!("{error}; {state}");
    }
    let Some((emptied, whole)) = discarded else {
        bail!("organismd finished without saying that it discarded anything; {state}");
    };
    if !done.started {
        bail!("the import was discarded, but {state}");
    }
    println!(
        "Discarded the import into App {app}: {emptied} half-written objects were emptied, and \
         {whole} whole ones stay"
    );
    eprintln!("An object that was to be replaced may be empty. To import again, add --replace.");
    Ok(())
}

/// A line of the answer.
#[derive(Deserialize)]
#[serde(tag = "control", rename_all = "camelCase")]
enum Word {
    Progress(Progress),
    Plan(Plan),
    /// One reason why nothing is imported. Others may follow.
    Refusal(Refusal),
    Error {
        message: String,
    },
    Imported {
        objects: u64,
        #[serde(default)]
        skipped: u64,
    },
    Discarded {
        emptied: u64,
        whole: u64,
    },
    /// The last one.
    Done(Done),
}

/// Shown by [`Words`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    /// `writing` comes before the first write.
    phase: String,
    #[serde(default)]
    objects: u64,
    #[serde(default)]
    objects_done: u64,
    #[serde(default)]
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    objects: u64,
    rows: u64,
    keys: u64,
    bytes: u64,
    #[serde(default)]
    overdue_alarms: u64,
    #[serde(default)]
    may_hold_data: u64,
    #[serde(default)]
    notices: Vec<String>,
}

impl Plan {
    /// As this command's output for a check, else the notices alone.
    fn show(&self, app: &str, args: &Args) {
        let mut lines = Vec::new();
        if args.check {
            lines.push(format!(
                "To import: {} objects with {} rows and {} keys, {}",
                self.objects,
                self.rows,
                self.keys,
                mebibytes(self.bytes)
            ));
        }
        if self.overdue_alarms > 0 {
            lines.push(format!(
                "Alarms that are overdue, and run when the App starts: {}",
                self.overdue_alarms
            ));
        }
        if args.check && self.may_hold_data > 0 {
            lines.push(format!(
                "Objects of the App that may hold data: {}",
                self.may_hold_data
            ));
        }
        lines.extend(
            self.notices
                .iter()
                .map(|notice| format!("Notice: {notice}")),
        );
        if args.check {
            lines.push(format!(
                "Not checked without stopping App {app}: whether those objects hold data, and \
                 whether its SQL and values are accepted. The import checks both before it writes."
            ));
        }
        for line in lines {
            let line = printable(&line);
            if args.check {
                println!("{line}");
            } else {
                eprintln!("{line}");
            }
        }
    }
}

#[derive(Deserialize)]
struct Refusal {
    id: Option<String>,
    name: Option<String>,
    message: String,
}

impl std::fmt::Display for Refusal {
    /// The message, after the object unless it names that itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let missing = |text: &&String| !self.message.contains(text.as_str());
        if let Some(name) = self.name.as_ref().filter(missing) {
            write!(f, "{name:?}: ")?;
        }
        if let Some(id) = self.id.as_ref().filter(missing) {
            write!(f, "object {id}: ")?;
        }
        f.write_str(&self.message)
    }
}

/// The lines of an answer that holds nothing but control lines.
struct Words {
    reply: Reply,
    lines: Lines,
    chunk: Bytes,
    shown: Shown,
}

impl Words {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            lines: Lines::default(),
            chunk: Bytes::new(),
            shown: Shown::default(),
        }
    }

    /// Fails with what ended the answer before its last line.
    async fn next(&mut self) -> Result<Word, (String, Left)> {
        loop {
            let mut rest = &self.chunk[..];
            let word = match self.lines.next(&mut rest) {
                Ok(Some(Piece::Record(Kind::Control, line))) => {
                    Some(objects::parse(line).map_err(|error| error.to_string()))
                }
                Ok(Some(_)) => Some(Err("a line is no control line".into())),
                Ok(None) => None,
                Err(error) => Some(Err(error.to_string())),
            };
            let read = self.chunk.len() - rest.len();
            self.chunk.advance(read);
            if let Some(word) = word {
                if let Ok(Word::Progress(progress)) = &word {
                    self.show(progress);
                }
                let unreadable = |reason| {
                    let reason = format!("organismd's answer can't be read: {reason}");
                    (reason, Left::Lost)
                };
                return word.map_err(unreadable);
            }
            self.chunk = match self.reply.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => {
                    let reason = "the connection ended before the answer did";
                    return Err((reason.into(), Left::Ended));
                }
                Err(error) => return Err((error.to_string(), Left::Lost)),
            };
        }
    }

    fn show(&mut self, progress: &Progress) {
        let Progress {
            phase,
            objects,
            objects_done,
            bytes,
        } = progress;
        if self.shown.is_due(phase) {
            let (phase, size) = (printable(phase), mebibytes(*bytes));
            eprintln!("{phase}: {objects_done} of {objects} objects, {size}");
        }
    }
}

/// A file that is checked, and then sent without being opened again.
struct Source {
    /// As shown.
    path: String,
    file: File,
    version: Version,
}

/// What changes when a file is written to.
#[derive(Clone, Copy, PartialEq)]
struct Version {
    length: u64,
    modified: SystemTime,
}

impl Version {
    fn of(metadata: &std::fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

impl Source {
    fn open(path: &Path) -> anyhow::Result<Self> {
        let shown = path.display().to_string();
        // Or opening a pipe would wait for its other end.
        let file = (File::options().read(true))
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("open {shown}"))?;
        let metadata = (file.metadata()).with_context(|| format!("look up {shown}"))?;
        if !metadata.is_file() {
            bail!("{shown} is no regular file");
        }
        let version = Version::of(&metadata).with_context(|| format!("look up {shown}"))?;
        Ok(Self {
            path: shown,
            file,
            version,
        })
    }

    /// Checks all of the file.
    async fn checked(self) -> anyhow::Result<Self> {
        let (sender, checked) = tokio::sync::oneshot::channel();
        // Not a thread of the runtime's, which would finish the file before an interrupted
        // command ends.
        std::thread::spawn(move || {
            let file = BufReader::with_capacity(CHUNK as usize, &self.file);
            let result = objects::check::check(file).map(|_| ());
            let _ = sender.send((self, result));
        });
        let (source, result) = checked.await.context("the check of the file ended early")?;
        result.map_err(|failed| anyhow!("{}: {failed}", source.path))?;
        let metadata = source.file.metadata()?;
        if Version::of(&metadata)? != source.version {
            bail!("{} changed while it was checked", source.path);
        }
        Ok(source)
    }

    /// A body of `names` and then the file, and its length. `sent` is set when all of it was
    /// handed over.
    fn body(mut self, names: Vec<u8>, sent: Arc<AtomicBool>) -> anyhow::Result<(Body, u64)> {
        (self.file.rewind()).with_context(|| format!("read {}", self.path))?;
        let length = names.len() as u64 + self.version.length;
        let upload = Upload {
            path: self.path,
            file: tokio::fs::File::from_std(self.file),
            version: self.version,
            names: names.into(),
            length,
            left: length,
            sent,
            shown: Shown::default(),
        };
        let body = futures::stream::try_unfold(upload, |mut upload| async move {
            let chunk = upload.next().await?;
            Ok::<_, io::Error>(chunk.map(|chunk| (chunk, upload)))
        });
        Ok((Body::from_stream(body), length))
    }
}

/// What is still to be sent.
struct Upload {
    path: String,
    file: tokio::fs::File,
    version: Version,
    names: Bytes,
    length: u64,
    left: u64,
    sent: Arc<AtomicBool>,
    shown: Shown,
}

impl Upload {
    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        if self.left == 0 {
            return Ok(None);
        }
        if self.shown.is_due("uploading") {
            let (sent, all) = (mebibytes(self.length - self.left), mebibytes(self.length));
            eprintln!("uploading: {sent} of {all}");
        }
        let chunk = if self.names.is_empty() {
            let size = CHUNK.min(self.left);
            let mut chunk = BytesMut::with_capacity(size as usize);
            (&mut self.file).take(size).read_buf(&mut chunk).await?;
            chunk.freeze()
        } else {
            self.names.split_to(self.names.len().min(CHUNK as usize))
        };
        self.left -= chunk.len() as u64;
        // Before the last byte leaves, so that organismd never has all of a changed file.
        if chunk.is_empty()
            || (self.left == 0 && Version::of(&self.file.metadata().await?)? != self.version)
        {
            let reason = format!("{} changed while it was sent", self.path);
            return Err(io::Error::other(reason));
        }
        if self.left == 0 {
            self.sent.store(true, Ordering::Relaxed);
        }
        Ok(Some(chunk))
    }
}

/// The names in the file at `path`, as the control lines that go before the exported file.
fn control_lines(path: &Path) -> anyhow::Result<Vec<u8>> {
    names_of(path, |file| name_lines(file, |_| {}))
}

/// The names in the file at `path`, in its order.
pub(in crate::client) fn read_names(path: &Path) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    names_of(path, |file| {
        name_lines(file, |name| names.push(name.to_owned()))
    })?;
    Ok(names)
}

/// What `read` makes of the names file at `path`, which has to hold a name.
fn names_of(
    path: &Path,
    read: impl FnOnce(BufReader<io::Take<File>>) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    let source = Source::open(path)?;
    if source.version.length > MAX_NAMES {
        bail!("{} is over {}", source.path, mebibytes(MAX_NAMES));
    }
    let lines = read(BufReader::new(source.file.take(MAX_NAMES)))
        .with_context(|| format!("names in {}", source.path))?;
    if lines.is_empty() {
        bail!("{} holds no names", source.path);
    }
    Ok(lines)
}

/// The control lines of the names in `file`, each of which `each` is given too.
fn name_lines(mut file: impl io::BufRead, mut each: impl FnMut(&str)) -> anyhow::Result<Vec<u8>> {
    let (mut names, mut lines) = (HashSet::new(), Vec::new());
    let mut line = Vec::new();
    for number in 1_u64.. {
        line.clear();
        if file.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        if text.is_empty() {
            continue;
        }
        let text = str::from_utf8(text).map_err(|_| anyhow!("line {number} isn't UTF-8"))?;
        let name = if text.starts_with('"') {
            serde_json::from_str(text).map_err(|_| {
                anyhow!("line {number} starts with a double quote, but is no JSON string")
            })?
        } else {
            text.to_owned()
        };
        let start = lines.len();
        // `json!` sorts the fields, and `control` has to be the first.
        lines.extend(format!("{{\"control\":\"name\",\"name\":{}}}\n", json!(name)).bytes());
        if lines.len() - start > MAX_HELD {
            bail!("line {number} holds a name that is too long");
        }
        each(&name);
        if !names.insert(name) {
            bail!("line {number} repeats a name");
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_control_lines() {
        let file = "lobby\n\n é \r\n\"a\\nb\"\n\"\"\n\"\\\"q\"\nlast";
        let lines = String::from_utf8(name_lines(file.as_bytes(), |_| {}).unwrap()).unwrap();
        let names = ["lobby", " é \r", "a\nb", "", "\"q", "last"];
        let expected: String = (names.iter())
            .map(|name| format!("{{\"control\":\"name\",\"name\":{}}}\n", json!(name)))
            .collect();
        assert_eq!(lines, expected);
        assert!(name_lines(&b"\n"[..], |_| {}).unwrap().is_empty());
    }

    #[test]
    fn a_bad_line_of_names_is_named() {
        let long = "x".repeat(MAX_HELD);
        for (file, expected) in [
            (&b"a\n\xff\n"[..], "line 2 isn't UTF-8"),
            (b"\"a\n", "line 1 starts with a double quote"),
            (b"\"a\" b\n", "line 1 starts with a double quote"),
            (b"a\n\nb\na\n", "line 4 repeats a name"),
            (b"/\n\"\\/\"\n", "line 2 repeats a name"),
            (long.as_bytes(), "line 1 holds a name that is too long"),
        ] {
            let error = name_lines(file, |_| {}).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_word_is_quoted_when_a_shell_needs_it() {
        for (word, expected) in [
            ("rooms-1.ndjson", "rooms-1.ndjson"),
            ("", "''"),
            ("my rooms", "'my rooms'"),
            ("it's $x", r"'it'\''s $x'"),
            ("~/é", "'~/é'"),
        ] {
            assert_eq!(quoted(OsStr::new(word)), expected);
        }
    }
}
