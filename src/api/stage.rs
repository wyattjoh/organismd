//! The upload of an import: it waits whole on disk, and is checked there, before
//! the App is stopped for it.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body_util::BodyExt as _;
use serde::Serialize;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::timeout;

use super::body::IDLE;
use crate::access::{Principal, Scope, Validity};
use crate::objects::check::{Checked, Failed, check, header as read_header};
use crate::objects::ids::Id;
use crate::objects::plan::{Names, Options, Plan, Reason, Refusal, plan};
use crate::supervisor::operator::OperatorError;
use crate::supervisor::{self, Destination, Staged, Supervisor};

/// What stays free on the disk beside an upload and the copier's databases.
const RESERVE: u64 = 1 << 30;
/// The most bytes of a name line or of the file's header, as their readers have it.
const MAX_LINE: usize = 64 * 1024;
/// How a line starts that stands before the file.
const CONTROL: &[u8] = b"{\"control\":";
/// When to try again while another upload is taken.
const RETRY_AFTER: HeaderValue = HeaderValue::from_static("30");
/// How long any upload may take, whatever its length.
const UPLOAD_BASE: Duration = Duration::from_secs(600);
/// The bytes a second that it has to keep up beside that.
const UPLOAD_RATE: u64 = 64 * 1024;
/// How often the client hears from a check.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// How long the client may take nothing of what waits for it.
const CLIENT_STALL: Duration = Duration::from_secs(60);
/// The most objects that a notice names.
const MAX_NOTICED: usize = 20;
/// The most characters of an error's text in a control line.
const MAX_MESSAGE: usize = 1000;

/// The one place for an upload, which it has until it is checked. Clones share
/// it.
#[derive(Clone)]
pub(super) struct Uploads(Arc<Semaphore>);

impl Default for Uploads {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }
}

/// Why an upload isn't taken.
pub(super) enum Refused {
    NoLength,
    /// Another is being taken.
    Taken,
    Space(String),
    Late,
    /// The client left, or what [`super::body::guard`] says.
    Incomplete,
    Stopping,
    Error(supervisor::Error),
}

impl From<supervisor::Error> for Refused {
    fn from(error: supervisor::Error) -> Self {
        Self::Error(error)
    }
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                Self::Space("the disk of organismd's dataDir is full".into())
            }
            _ => {
                let error = anyhow::Error::from(error).context("stage the file to import");
                Self::Error(supervisor::Error::Internal(error))
            }
        }
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::NoLength => (
                StatusCode::LENGTH_REQUIRED,
                "an import needs a Content-Length".into(),
            ),
            Self::Taken => {
                let message = "organismd is taking another import's file; try again later";
                let mut response =
                    super::error(StatusCode::SERVICE_UNAVAILABLE, message.to_owned());
                (response.headers_mut()).insert(header::RETRY_AFTER, RETRY_AFTER);
                return response;
            }
            Self::Space(message) => (StatusCode::INSUFFICIENT_STORAGE, message),
            Self::Late => (
                StatusCode::REQUEST_TIMEOUT,
                "timed out reading the request body".into(),
            ),
            Self::Incomplete => (StatusCode::BAD_REQUEST, "the upload was cut short".into()),
            Self::Stopping => (
                StatusCode::SERVICE_UNAVAILABLE,
                "organismd is stopping".into(),
            ),
            Self::Error(error) => return error.into_response(),
        };
        super::error(status, message)
    }
}

/// An upload that is whole, but not checked yet.
pub(super) struct Upload {
    file: File,
    names: Option<Names>,
    _place: OwnedSemaphorePermit,
}

impl Uploads {
    /// Takes the whole of `body` into a file in `dir`, which has no name, so
    /// that it goes with its last handle. Refuses it as soon as what came
    /// says that it can't go `to` the class.
    pub(super) async fn take(
        &self,
        headers: &HeaderMap,
        body: Body,
        dir: &Path,
        to: &Destination,
        named: bool,
        mut stopping: watch::Receiver<bool>,
    ) -> Result<Upload, Refused> {
        let length = (headers.get(header::CONTENT_LENGTH))
            .and_then(|length| length.to_str().ok()?.parse::<u64>().ok())
            .ok_or(Refused::NoLength)?;
        let place = (self.0.clone().try_acquire_owned()).map_err(|_| Refused::Taken)?;
        check_space(free_space(dir)?, length)?;
        let staged = timeout(allowance(length), stage(body, dir, to, named));
        let (file, names) = tokio::select! {
            biased;
            _ = stopping.wait_for(|stopping| *stopping) => return Err(Refused::Stopping),
            staged = staged => staged.map_err(|_| Refused::Late)??,
        };
        Ok(Upload {
            file,
            names,
            _place: place,
        })
    }
}

/// How long an upload of `length` bytes may have the only place. A debug build
/// takes `ORGANISM_TEST_UPLOAD_MS` instead, for tests that can't wait that long.
fn allowance(length: u64) -> Duration {
    let test = cfg!(debug_assertions)
        .then(|| std::env::var("ORGANISM_TEST_UPLOAD_MS").ok())
        .flatten();
    let test = test.and_then(|millis| millis.parse().ok());
    test.map_or_else(
        || UPLOAD_BASE + Duration::from_secs(length / UPLOAD_RATE),
        Duration::from_millis,
    )
}

/// The copier keeps each open object's database on the same disk.
fn check_space(free: u64, length: u64) -> Result<(), Refused> {
    let needed = length.saturating_mul(2).saturating_add(RESERVE);
    if free >= needed {
        return Ok(());
    }
    let mebibytes = |bytes: u64| bytes.div_ceil(1 << 20);
    Err(Refused::Space(format!(
        "an import of this file needs {} MiB free on the disk of organismd's dataDir, which has {} MiB",
        mebibytes(needed),
        free >> 20
    )))
}

/// The bytes that organismd may still write to the disk of `dir`. A debug build
/// takes `ORGANISM_TEST_FREE_BYTES` instead, for tests that can't fill a disk.
fn free_space(dir: &Path) -> io::Result<u64> {
    if cfg!(debug_assertions)
        && let Ok(free) = std::env::var("ORGANISM_TEST_FREE_BYTES")
    {
        return free.parse().map_err(io::Error::other);
    }
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends with a zero byte, and `statvfs` fills `stat` when it answers 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stat.assume_init()
    };
    // Their types differ between platforms.
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    Ok(free)
}

/// Writes the file, and reads the name lines before it.
async fn stage(
    mut body: Body,
    dir: &Path,
    to: &Destination,
    named: bool,
) -> Result<(File, Option<Names>), Refused> {
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let mut start = Start::new(named);
    let mut started = false;
    loop {
        // The socket's requests have no such limit of their own.
        let frame = (timeout(IDLE, body.frame()).await).map_err(|_| Refused::Late)?;
        let Some(frame) = frame else {
            break;
        };
        let Ok(chunk) = frame.map_err(|_| Refused::Incomplete)?.into_data() else {
            continue;
        };
        if started {
            file.write_all(&chunk).await?;
        } else if let Some((line, rest)) = start.take(&chunk).map_err(invalid)? {
            let header = read_header(&line).map_err(invalid)?;
            to.refuse(&header, named)?;
            file.write_all(&line).await?;
            file.write_all(rest).await?;
            started = true;
        }
    }
    if !started {
        let message = "the upload ends before the first line of an export does";
        return Err(supervisor::Error::Invalid(message.into()).into());
    }
    // The last write's failure shows only here.
    file.flush().await?;
    let mut file = file.into_std().await;
    file.rewind()?;
    Ok((file, named.then_some(start.names)))
}

fn invalid(failed: Failed) -> supervisor::Error {
    supervisor::Error::Invalid(failed.to_string())
}

/// What comes before the second line of the file: the name lines, if there are
/// any, and the header.
struct Start {
    named: bool,
    names: Names,
    /// The line that isn't whole yet.
    held: Vec<u8>,
}

/// The header, and what follows it in the chunk that it ended in.
type Header<'c> = (Vec<u8>, &'c [u8]);

impl Start {
    fn new(named: bool) -> Self {
        Self {
            named,
            names: Names::default(),
            held: Vec::new(),
        }
    }

    /// Takes the next chunk. Once the header ends in it, returns that and what
    /// follows it.
    fn take<'c>(&mut self, mut chunk: &'c [u8]) -> Result<Option<Header<'c>>, Failed> {
        loop {
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let (line, rest) = chunk.split_at(newline.map_or(chunk.len(), |at| at + 1));
            if self.held.len() + line.len() > MAX_LINE {
                let what = match self.is_name() {
                    true => "a name line",
                    false => "its first line",
                };
                return Err(Failed::Refused(format!("{what} is over {MAX_LINE} bytes")));
            }
            self.held.extend_from_slice(line);
            chunk = rest;
            if newline.is_none() {
                return Ok(None);
            }
            if !self.is_name() {
                return Ok(Some((std::mem::take(&mut self.held), chunk)));
            }
            self.names.add(&self.held)?;
            self.held.clear();
        }
    }

    fn is_name(&self) -> bool {
        self.named && self.held.starts_with(CONTROL)
    }
}

/// A line of the answer. The tag comes first, as `objects.rs` asks for.
#[derive(Serialize)]
#[serde(
    tag = "control",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Line<'a> {
    Progress {
        phase: &'a str,
        objects: u64,
        objects_done: u64,
        bytes: u64,
    },
    Plan {
        objects: u64,
        rows: u64,
        keys: u64,
        bytes: u64,
        overdue_alarms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        may_hold_data: Option<u64>,
        notices: Vec<String>,
    },
    Refusal {
        reason: Reason,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        message: &'a str,
    },
    Error {
        message: String,
    },
    Done {
        started: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        held: Option<String>,
    },
}

impl Line<'_> {
    fn error(message: &str) -> Self {
        Self::Error {
            message: message.chars().take(MAX_MESSAGE).collect(),
        }
    }

    fn write(&self, lines: &mut Vec<u8>) {
        serde_json::to_writer(&mut *lines, self).expect("a control line serializes");
        lines.push(b'\n');
    }
}

/// Checks an upload and starts its import. A task owns it, never the request
/// it answers.
pub(super) struct Import {
    pub supervisor: Arc<Supervisor>,
    pub principal: Principal,
    pub validity: Validity,
    pub stopping: watch::Receiver<bool>,
    pub to: Destination,
    pub options: Options,
}

impl Import {
    /// Sends `lines` what the check finds, and, should the import start, what
    /// that sends to `importing`. A client that leaves ends the check.
    pub(super) async fn run(
        self,
        upload: Upload,
        lines: mpsc::Sender<Bytes>,
        importing: oneshot::Sender<mpsc::Receiver<Bytes>>,
    ) {
        let Self {
            supervisor,
            principal,
            validity,
            stopping,
            to,
            options,
        } = self;
        let (name, created) = (to.name.clone(), to.created);
        let scope = super::scope_of(&principal);
        let mut stop = stopping.clone();
        let examined = tokio::select! {
            biased;
            () = lines.closed() => return,
            _ = stop.wait_for(|stopping| *stopping) => Err("organismd is stopping".into()),
            examined = examine(&supervisor, &to, scope, options, upload, &lines) => examined,
        };
        let admitted = supervisor.still_admits(&to, scope).is_ok();
        let mut last = Vec::new();
        match examined {
            Ok(Some(staged)) => {
                let started = supervisor.import_objects(to, staged, scope, validity, stopping);
                match started.await {
                    Ok(body) => {
                        // Without its client the receiver goes, which the import sees.
                        let _ = importing.send(body);
                        return;
                    }
                    Err(OperatorError::Failure(error)) => {
                        Line::error(&error.message()).write(&mut last);
                    }
                    Err(OperatorError::Unavailable(message)) => {
                        Line::error(&message).write(&mut last);
                    }
                }
            }
            // Its lines say why not.
            Ok(None) => {}
            Err(reason) => Line::error(&reason).write(&mut last),
        }
        let held = (admitted)
            .then(|| supervisor.held_after_import(&name, created))
            .flatten();
        Line::Done {
            started: held.is_none(),
            held,
        }
        .write(&mut last);
        let _ = timeout(CLIENT_STALL, lines.send(last.into())).await;
    }
}

/// Checks the file and sends what it holds, and every reason not to import it
/// that is known while the App serves. Returns it if there is none and it isn't
/// only to be checked.
async fn examine(
    supervisor: &Supervisor,
    to: &Destination,
    scope: Option<&Scope>,
    options: Options,
    upload: Upload,
    lines: &mpsc::Sender<Bytes>,
) -> Result<Option<Staged>, String> {
    let reading = Arc::new(Reading::default());
    let _cancel = Cancel(reading.clone());
    let unique_key = to.unique_key().to_owned();
    let checking = tokio::task::spawn_blocking({
        let reading = reading.clone();
        move || check_upload(upload, options, &unique_key, &reading)
    });
    let checked = with_progress(checking, &reading, lines).await;
    let mut staged = (checked.map_err(|_| "the check of the file failed".to_owned())?)
        .map_err(|failed| failed.to_string())?;
    let admitted = || (supervisor.still_admits(to, scope)).map_err(|error| error.message());
    admitted()?;
    let (checked, plan) = (&staged.checked, &mut staged.plan);
    let mut notices = to.notices(&checked.header);
    if options.skip_unnamed && !plan.unnamed.is_empty() {
        notices.push(format!(
            "{} objects of the file have no name and are left out",
            plan.unnamed.len()
        ));
    }
    let unfinished = supervisor.unfinished_import(&to.name, to.created);
    let resumes = unfinished.as_ref() == Some(&plan.digest);
    let mut may_hold_data = None;
    if options.check {
        let held = with_progress(supervisor.may_hold_data(to), &reading, lines);
        let held = (held.await)
            .map_err(|error| format!("could not look up which objects may hold data: {error:#}"))?;
        let holding: Vec<_> = (plan.targets.iter())
            .filter(|target| held.contains(&target.id))
            .map(|target| (target.id, target.name.clone()))
            .collect();
        may_hold_data = Some(holding.len() as u64);
        if options.replace && !holding.is_empty() {
            notices.push(replaced(&holding));
        } else if resumes {
            // The import that it goes on with may have written them.
        } else {
            for (id, name) in holding {
                let message = "it may hold data, which only an import with --replace overwrites";
                let (reason, name) = (Reason::HoldsData, name.as_deref());
                plan.refuse(Refusal::new(reason, Some(id), name, message));
            }
        }
    }
    // The listing may have taken long too.
    admitted()?;
    let mut told = Vec::new();
    summary(checked, plan, may_hold_data, notices).write(&mut told);
    for refusal in &plan.refusals {
        Line::Refusal {
            reason: refusal.reason,
            id: refusal.id.map(|id| id.to_string()),
            name: refusal.name.as_deref(),
            message: &refusal.message,
        }
        .write(&mut told);
    }
    if plan.more_refusals > 0 {
        let more = format!("there are {} more reasons like these", plan.more_refusals);
        Line::error(&more).write(&mut told);
    }
    let other = unfinished.is_some() && !resumes;
    if other {
        let name = &to.name;
        let reason = format!(
            "App {name} stays stopped after another import, or one with other options: run that one again, or `organismctl do {name} discard`, first"
        );
        Line::error(&reason).write(&mut told);
    }
    let memory = checked.over_ceiling(&to.name, to.ceiling_mb);
    if let Some(reason) = &memory {
        Line::error(reason).write(&mut told);
    }
    let refused = other || memory.is_some() || !plan.refusals.is_empty();
    (timeout(CLIENT_STALL, lines.send(told.into())).await)
        .map_err(|_| "the client takes no answer".to_owned())?
        .map_err(|_| "the client went away".to_owned())?;
    Ok((!refused && !options.check).then_some(staged))
}

/// Waits for `work`, and lets the client hear meanwhile that it goes on.
async fn with_progress<T>(
    work: impl Future<Output = T>,
    reading: &Reading,
    lines: &mpsc::Sender<Bytes>,
) -> T {
    let mut work = std::pin::pin!(work);
    let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return done,
            _ = tick.tick() => {
                let mut line = Vec::new();
                Line::Progress {
                    phase: "checking",
                    objects: 0,
                    objects_done: 0,
                    bytes: reading.bytes.load(Ordering::Relaxed),
                }
                .write(&mut line);
                // A client that is slow to read misses one.
                let _ = lines.try_send(line.into());
            }
        }
    }
}

/// Names the objects that a check found, as far as a line has room.
fn replaced(holding: &[(Id, Option<Box<str>>)]) -> String {
    let shown: Vec<_> = (holding.iter().take(MAX_NOTICED))
        .map(|(id, _)| id.to_string())
        .collect();
    let more = match holding.len() - shown.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let shown = shown.join(", ");
    format!("these objects may hold data, which would be replaced: {shown}{more}")
}

/// What the import would write.
fn summary(
    checked: &Checked,
    plan: &Plan,
    may_hold_data: Option<u64>,
    notices: Vec<String>,
) -> Line<'static> {
    let now = i64::try_from(crate::lease::now_ms()).unwrap_or(i64::MAX);
    let (mut rows, mut keys, mut bytes, mut overdue_alarms) = (0, 0, 0, 0);
    for target in &plan.targets {
        let object = &checked.objects[target.object];
        rows += object.rows;
        keys += object.keys;
        bytes += object.bytes;
        overdue_alarms += u64::from(object.alarm.is_some_and(|alarm| alarm <= now));
    }
    Line::Plan {
        objects: plan.targets.len() as u64,
        rows,
        keys,
        bytes,
        overdue_alarms,
        may_hold_data,
        notices,
    }
}

/// How far a check is, and whether nobody waits for it any more.
#[derive(Default)]
struct Reading {
    bytes: AtomicU64,
    cancelled: AtomicBool,
}

/// Ends the check when it goes: a blocking thread can't be dropped.
struct Cancel(Arc<Reading>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }
}

struct Watched<'a> {
    file: &'a File,
    reading: &'a Reading,
}

impl Read for Watched<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.reading.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::other("nobody waits for it any more"));
        }
        let read = self.file.read(buffer)?;
        self.reading.bytes.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

/// Reads all of the upload, which has its place for as long.
fn check_upload(
    upload: Upload,
    options: Options,
    unique_key: &str,
    reading: &Reading,
) -> Result<Staged, Failed> {
    let Upload {
        mut file,
        names,
        _place,
    } = upload;
    let watched = Watched {
        file: &file,
        reading,
    };
    let checked = check(BufReader::with_capacity(256 * 1024, watched))?;
    let plan = plan(&checked, names.as_ref(), unique_key, &options)?;
    file.rewind()?;
    Ok(Staged {
        file,
        checked,
        plan,
        options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_longer_upload_may_take_longer() {
        assert_eq!(allowance(0), UPLOAD_BASE);
        assert_eq!(allowance(1 << 30), UPLOAD_BASE + Duration::from_secs(16384));
    }

    /// The names, the header and the rest that `upload` has, read in chunks of
    /// `size`.
    fn start(upload: &[u8], named: bool, size: usize) -> Option<(Names, Vec<u8>, Vec<u8>)> {
        let mut start = Start::new(named);
        let mut chunks = upload.chunks(size);
        while let Some(chunk) = chunks.next() {
            if let Some((line, rest)) = start.take(chunk).ok()? {
                let rest = [rest, &chunks.collect::<Vec<_>>().concat()].concat();
                return Some((start.names, line, rest));
            }
        }
        None
    }

    #[test]
    fn names_are_told_from_the_file_however_the_upload_is_cut() {
        let name = "{\"control\":\"name\",\"name\":\"lobby\"}\n";
        let (header, rest) = ("{\"kind\":\"header\"}\n", "{\"control\":1}\nmore");
        for count in [0, 1, 3] {
            let names = name.repeat(count);
            let mut expected = Names::default();
            (0..count).for_each(|_| expected.add(name.as_bytes()).unwrap());
            let upload = [&names, header, rest].concat();
            for size in 1..=upload.len() {
                let (read, line, after) = start(upload.as_bytes(), true, size).unwrap();
                assert_eq!(format!("{read:?}"), format!("{expected:?}"), "{size}");
                assert_eq!(line, header.as_bytes(), "{size}");
                assert_eq!(after, rest.as_bytes(), "{size}");
            }
            assert!(start(names.as_bytes(), true, 7).is_none());
        }
        // Without `names=true` such a line is taken for the file's first.
        let (names, line, _) = start(name.as_bytes(), false, 9).unwrap();
        assert!(names.is_empty());
        assert_eq!(line, name.as_bytes());
    }

    #[tokio::test]
    async fn a_client_hears_of_work_that_takes_long() {
        let (lines, mut sent) = mpsc::channel(64);
        let work = tokio::time::sleep(PROGRESS_INTERVAL + Duration::from_secs(1));
        with_progress(work, &Reading::default(), &lines).await;
        drop(lines);
        let mut count = 0;
        while let Some(line) = sent.recv().await {
            assert!(line.starts_with(b"{\"control\":\"progress\""), "{line:?}");
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn an_endless_first_line_is_refused() {
        for size in [1000, MAX_LINE + 1] {
            let mut line = vec![b'x'; MAX_LINE - 1];
            line.push(b'\n');
            assert!(start(&line, true, size).is_some());
            line.insert(0, b'x');
            assert!(start(&line, true, size).is_none());
        }
    }

    #[test]
    fn an_upload_leaves_room_for_the_databases() {
        for (free, length, enough) in [
            (RESERVE, 0, true),
            (RESERVE + 199, 100, false),
            (RESERVE + 200, 100, true),
            (u64::MAX - 1, u64::MAX, false),
        ] {
            assert_eq!(check_space(free, length).is_ok(), enough, "{free} {length}");
        }
        assert!(free_space(Path::new("/")).unwrap() > 0);
    }

    #[test]
    fn a_control_line_starts_with_its_kind() {
        let mut lines = Vec::new();
        Line::Progress {
            phase: "checking",
            objects: 0,
            objects_done: 0,
            bytes: 7,
        }
        .write(&mut lines);
        Line::Done {
            started: true,
            held: None,
        }
        .write(&mut lines);
        assert_eq!(
            String::from_utf8(lines).unwrap(),
            "{\"control\":\"progress\",\"phase\":\"checking\",\"objects\":0,\"objectsDone\":0,\"bytes\":7}\n\
             {\"control\":\"done\",\"started\":true}\n"
        );
    }

    #[test]
    fn a_check_that_nobody_waits_for_ends() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(1 << 20).unwrap();
        let reading = Arc::new(Reading::default());
        let mut watched = Watched {
            file: &file,
            reading: &reading,
        };
        assert_eq!(watched.read(&mut [0; 9]).unwrap(), 9);
        assert_eq!(reading.bytes.load(Ordering::Relaxed), 9);
        drop(Cancel(reading.clone()));
        assert!(watched.read(&mut [0; 9]).is_err());
    }
}
