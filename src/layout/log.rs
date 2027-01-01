//! An object's log in the bucket, as workerd's `cluster/log.rs` writes and
//! reads it (1.20261229.1; `src/workerd/frames.capnp` is its schema). Only
//! what a conversion needs of it: the names, snapshots, and the replay of a
//! session.
//!
//! Under the object, each file gzipped: `snapshot/<session>/<frame>`, the
//! whole state, and `log/<session>/<end>`, the frames after it. Numbers are
//! length-prefixed hex, sessions and snapshot frames descending.

use std::io::{Read, Write as _};

use anyhow::{Context as _, bail, ensure};

use crate::frames_capnp::{SnapshotJustification, frame, lane_description, snapshot_header};

/// The lane of an object's own database.
pub const DB: &str = "db";

/// The most that is read of an index, that its files unpack to together, that
/// its database holds, and that its rows take: 1 GiB each. An App can write
/// its Prefix, so without it one could make a conversion take all memory. An
/// index would need millions of alarms to get there.
pub const LIMIT: u64 = 1 << 30;

/// The most a snapshot's header may take, in words of 8 bytes: 1 MiB.
const HEADER_LIMIT: usize = 1 << 17;

/// The most of a frame that [`Lanes`] keeps, in bytes.
const FRAME_LIMIT: u64 = 1 << 20;

/// The most that [`Lanes`] unpacks of one object's log: 64 GiB. workerd replaces
/// a log by a snapshot, of which only the header is read, once its files take
/// more than the snapshot's, both compressed. So only a large object whose
/// changes compress far better than the rest of it could need more, and it is
/// refused.
const LANES_LIMIT: u64 = 1 << 36;

/// The most lanes an object may have, freed numbers included, as many as
/// workerd numbers facets.
const MAX_LANES: usize = 1 << 16;

/// The most segments a message may have, as `capnp` reads it.
const SEGMENTS: u32 = 512;

/// Only an alarm index is replayed, which is one database.
pub const SECOND_LANE: &str = "it holds other databases than the index";

/// One file of a session's log: a batch up to frame `frame`, or a snapshot
/// the log continues from at `frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct File {
    pub snapshot: bool,
    pub session: u32,
    pub frame: u32,
}

impl File {
    /// Its key below the object.
    pub fn key(&self) -> String {
        let session = descending(self.session.into());
        match self.snapshot {
            true => format!("snapshot/{session}/{}", descending(self.frame.into())),
            false => format!("log/{session}/{}", ascending(self.frame.into())),
        }
    }

    /// The file whose key below the object is `key`. workerd ignores any
    /// other key too (`Log::list`).
    pub fn parse(key: &str) -> Option<Self> {
        let mut parts = key.split('/');
        let snapshot = match parts.next()? {
            "snapshot" => true,
            "log" => false,
            _ => return None,
        };
        let session = u32::try_from(parse(parts.next()?, false)?).ok()?;
        let frame = u32::try_from(parse(parts.next()?, !snapshot)?).ok()?;
        parts.next().is_none().then_some(Self {
            snapshot,
            session,
            frame,
        })
    }
}

/// What a replay of `files`, a session's, reads, in order: the newest
/// snapshot, then each batch past it (`plan`).
pub fn plan(files: &[File]) -> Vec<File> {
    let snapshot = (files.iter().filter(|file| file.snapshot)).max_by_key(|file| file.frame);
    let from = snapshot.map_or(0, |file| file.frame);
    let past = files
        .iter()
        .filter(|file| !file.snapshot && file.frame > from);
    let mut batches: Vec<_> = past.copied().collect();
    batches.sort_by_key(|file| file.frame);
    snapshot.into_iter().copied().chain(batches).collect()
}

/// Hex, prefixed with its length so that names sort as numbers: `a0`, `a1`,
/// .., `bff`.
pub fn ascending(value: u64) -> String {
    let hex = format!("{value:x}");
    format!("{}{hex}", char::from(b'a' + hex.len() as u8 - 1))
}

/// Likewise, sorting in reverse: `zf`, `ze`, .., `y00`.
pub fn descending(value: u64) -> String {
    let hex = format!("{value:x}");
    let digits: String = hex.bytes().map(|digit| char::from(flip(digit))).collect();
    format!("{}{digits}", char::from(b'z' + 1 - hex.len() as u8))
}

/// A hex digit's complement, `0` for `f`.
fn flip(digit: u8) -> u8 {
    let value = match digit {
        b'a'.. => digit - b'a' + 10,
        _ => digit - b'0',
    };
    b"fedcba9876543210"[usize::from(value)]
}

/// The number an [`ascending`] name stands for, or a [`descending`] one.
pub fn parse(name: &str, ascending: bool) -> Option<u64> {
    let (&prefix, digits) = name.as_bytes().split_first()?;
    let length = match ascending {
        true => prefix.checked_sub(b'a')?.checked_add(1)?,
        false => (b'z' + 1).checked_sub(prefix)?,
    };
    let valid = |digit: &u8| matches!(digit, b'0'..=b'9' | b'a'..=b'f');
    if digits.len() != usize::from(length) || !digits.iter().all(valid) {
        return None;
    }
    let digits = digits
        .iter()
        .map(|&digit| char::from(if ascending { digit } else { flip(digit) }));
    u64::from_str_radix(&digits.collect::<String>(), 16).ok()
}

/// The snapshot `file`: `database`, closed and checkpointed, as the object's
/// only lane.
pub fn snapshot(file: File, database: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut message = capnp::message::Builder::new_default();
    let mut header = message.init_root::<snapshot_header::Builder>();
    header.set_session(file.session);
    header.set_frame(file.frame);
    header.set_justification(SnapshotJustification::ColdStartMitigation);
    let mut lane = header.init_lanes(1).get(0);
    lane.set_name(DB);
    lane.init_sqlite().set_database_size(database.len() as u64);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    capnp::serialize::write_message(&mut encoder, &message)?;
    encoder.write_all(database)?;
    Ok(encoder.finish()?)
}

/// One database of an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lane {
    pub name: String,
    pub database: Vec<u8>,
}

/// The bound workerd reads a message with (`options`).
fn options() -> capnp::message::ReaderOptions {
    *capnp::message::ReaderOptions::new().traversal_limit_in_words(Some(1 << 27))
}

/// An object's state, replayed from its log. A snapshot sets it whole; the
/// batches after it change its lanes by number and move `next` on.
#[derive(Debug, Default)]
pub struct Replay {
    /// The session and sequence of the next frame.
    pub next: (u32, u32),
    /// Each lane by number, `None` for a number freed.
    pub lanes: Vec<Option<Lane>>,
    /// The furthest end of a batch skipped for starting past `next`, which a
    /// later batch must reach.
    skipped: Option<(u32, u32)>,
}

/// The state of `session` that `files`, its [`plan`] with each file's bytes,
/// hold: nothing for none (`restore`, `Replay::finish`).
///
/// It follows workerd's `Replay` and is stricter where workerd would go on
/// with a file it never writes: a file must hold what its name says, a new
/// lane must be a `sqlitePages` one at a free number, and a frame's pages
/// must have one size. There may be no second lane.
pub fn replay(session: u32, files: &[(File, impl AsRef<[u8]>)]) -> anyhow::Result<Replay> {
    replay_within(session, files, LIMIT)
}

/// [`replay`], with at most `limit` bytes unpacked from all of `files` and
/// added to the database by its new sizes.
pub fn replay_within(
    session: u32,
    files: &[(File, impl AsRef<[u8]>)],
    limit: u64,
) -> anyhow::Result<Replay> {
    let mut left = limit;
    let mut replay = Replay {
        next: (session, 0),
        ..Replay::default()
    };
    for (file, body) in files {
        let applied = match file.snapshot {
            true => Replay::unpack(body.as_ref(), &mut left).and_then(|snapshot| {
                let at = (file.session, file.frame);
                ensure!(snapshot.next == at, "it is another snapshot's");
                replay = snapshot;
                Ok(())
            }),
            false => replay.batch(*file, body.as_ref(), &mut left),
        };
        applied.with_context(|| file.key())?;
    }
    // `Replay::check_gaps`.
    if let Some(end) = replay.skipped.filter(|end| replay.next < *end) {
        bail!("the log is missing frames before {}", end.1);
    }
    Ok(replay)
}

/// The sequences of a batch's last frame, and whether it applied: a merged
/// run's frames, one for each lane, share them.
type Run = Option<((u32, u32), bool)>;

/// Whether `frame` of the batch `file` is to be applied where `next` is the
/// next frame, which then moves past it. `None` if it starts past that.
fn applies(
    frame: frame::Reader,
    file: File,
    next: &mut (u32, u32),
    run: &mut Run,
) -> anyhow::Result<Option<bool>> {
    ensure!(
        frame.get_session() == file.session,
        "a frame of another session"
    );
    let last = frame.get_sequence();
    let first = match frame.which()? {
        frame::Pages(pages) => pages.get_first(),
        _ => last,
    };
    ensure!(
        first <= last && last < file.frame,
        "a frame outside its batch"
    );
    let applies = match *run {
        Some((sequences, applies)) if sequences == (first, last) => applies,
        _ if (file.session, last) < *next => false,
        _ if (file.session, first) > *next => return Ok(None),
        // Pages that a frame before already applied are written again, the
        // same or newer.
        _ => {
            *next = (file.session, last + 1);
            true
        }
    };
    *run = Some(((first, last), applies));
    Ok(Some(applies))
}

impl Replay {
    /// The state the snapshot `file`, gzipped, holds (`Replay::snapshot`).
    pub fn snapshot(file: &[u8]) -> anyhow::Result<Self> {
        Self::unpack(file, &mut LIMIT.clone())
    }

    /// [`Replay::snapshot`], taking what it unpacks from `left`.
    fn unpack(file: &[u8], left: &mut u64) -> anyhow::Result<Self> {
        // One byte more, so that the end is always read, where the decoder
        // checks the checksum.
        let mut file = flate2::read::GzDecoder::new(file).take(left.saturating_add(1));
        let mut bounded = options();
        bounded.traversal_limit_in_words(Some(HEADER_LIMIT));
        let message = capnp::serialize::read_message(&mut file, bounded)?;
        let header = message.get_root::<snapshot_header::Reader>()?;
        let mut lanes = Vec::new();
        for lane in header.get_lanes()? {
            ensure!(lanes.is_empty(), SECOND_LANE);
            lanes.push(match lane.which()? {
                snapshot_header::lane::Deleted(()) => None,
                snapshot_header::lane::Sqlite(sqlite) => {
                    let size = sqlite.get_database_size();
                    ensure!(
                        size < file.limit(),
                        "a database of {size} bytes, over the limit"
                    );
                    let mut database = Vec::new();
                    file.by_ref().take(size).read_to_end(&mut database)?;
                    ensure!(
                        database.len() as u64 == size,
                        "a snapshot shorter than its database"
                    );
                    Some(Lane {
                        name: lane.get_name()?.to_str()?.to_string(),
                        database,
                    })
                }
                _ => bail!("a lane of a kind workerd does not write"),
            });
        }
        ensure!(file.limit() > 0, "a header over the limit");
        *left = file.limit() - 1;
        let rest = file.read(&mut [0])?;
        ensure!(rest == 0, "a snapshot longer than its lanes");
        Ok(Self {
            next: (header.get_session(), header.get_frame()),
            lanes,
            skipped: None,
        })
    }

    /// Applies the batch `file`, whose gzipped bytes are `body`
    /// (`Replay::apply`). One that starts past the next frame is skipped: a
    /// later, wider one must cover it.
    /// What it unpacks is taken from `left`.
    fn batch(&mut self, file: File, body: &[u8], left: &mut u64) -> anyhow::Result<()> {
        // To the end first, where the decoder checks the checksum, so that
        // nothing of a corrupt batch is applied.
        let mut frames = Vec::new();
        let decoder = flate2::read::GzDecoder::new(body);
        (decoder.take(left.saturating_add(1))).read_to_end(&mut frames)?;
        *left = (left.checked_sub(frames.len() as u64))
            .context("the files unpack to more than is read, over the limit")?;
        let end = (file.session, file.frame);
        let mut run = None;
        let mut rest = &frames[..];
        while let Some(message) = capnp::serialize::try_read_message(&mut rest, options())? {
            let frame = message.get_root::<frame::Reader>()?;
            let Some(applies) = applies(frame, file, &mut self.next, &mut run)? else {
                self.skipped = self.skipped.max(Some(end));
                return Ok(());
            };
            if applies {
                self.frame(frame, left)?;
            }
        }
        ensure!(self.next >= end, "a batch shorter than its name says");
        Ok(())
    }

    /// The live lane `number` (`Replay::lane`).
    fn lane(&mut self, number: u32) -> anyhow::Result<&mut Lane> {
        let lane = self.lanes.get_mut(number as usize);
        (lane.and_then(Option::as_mut))
            .with_context(|| format!("a frame on lane {number}, which is not live"))
    }

    /// Makes `lane` lane `number` (`Replay::create`), which must be free or
    /// the next one (`Cursor::free`), and the only live one.
    fn create(&mut self, number: u32, lane: Lane) -> anyhow::Result<()> {
        let number = number as usize;
        if number == self.lanes.len() {
            self.lanes.push(None);
        }
        let free = self.lanes.get(number).is_some_and(Option::is_none);
        ensure!(free, "a new lane at a number that is not free");
        // workerd takes the lowest free number.
        ensure!(number == 0, SECOND_LANE);
        self.lanes[number] = Some(lane);
        Ok(())
    }

    /// Applies one frame (`Replay::frame`). What a database grows by is taken
    /// from `left`.
    fn frame(&mut self, frame: frame::Reader, left: &mut u64) -> anyhow::Result<()> {
        let number = frame.get_lane();
        match frame.which()? {
            frame::NewLane(lane) => {
                let lane = lane?;
                ensure!(
                    matches!(lane.which()?, lane_description::SqlitePages(())),
                    "a lane of a kind workerd does not write"
                );
                let name = lane.get_name()?.to_str()?.to_string();
                let database = Vec::new();
                self.create(number, Lane { name, database })
            }
            frame::CloneLane(lane) => {
                // A copy leaves two.
                self.lane(lane.get_from())?;
                bail!(SECOND_LANE)
            }
            frame::DeleteLane(()) => {
                self.lane(number)?;
                self.lanes[number as usize] = None;
                Ok(())
            }
            frame::Initialize(image) => {
                self.lane(number)?.database = image?.to_vec();
                Ok(())
            }
            frame::Pages(group) => {
                let before = self.lane(number)?.database.len() as u64;
                let (pages, commit) = (group.get_list()?, u64::from(group.get_commit()));
                // workerd takes the database's new size from the pages
                // written, and leaves it when there are none.
                if pages.is_empty() {
                    return Ok(());
                }
                let page_size = pages.get(0).get_data()?.len();
                ensure!(
                    page_size.is_power_of_two() && (512..=65536).contains(&page_size),
                    "a page of {page_size} bytes"
                );
                let size = commit * page_size as u64;
                // Every time it grows, since a log could shrink the database
                // and grow it again without end.
                *left = (left.checked_sub(size.saturating_sub(before)))
                    .context("a database that grows by more than is read, over the limit")?;
                let database = &mut self.lane(number)?.database;
                database.resize(size as usize, 0);
                for page in pages {
                    let (number, data) = (page.get_number(), page.get_data()?);
                    ensure!(data.len() == page_size, "pages of different sizes");
                    ensure!(number > 0, "a page numbered 0");
                    // workerd writes one past the end and then cuts it off.
                    if u64::from(number) <= commit {
                        let at = (number as usize - 1) * page_size;
                        database[at..at + page_size].copy_from_slice(data);
                    }
                }
                Ok(())
            }
            _ => bail!("a frame of a kind workerd does not write"),
        }
    }

    /// The object's own database.
    pub fn database(&self) -> anyhow::Result<&[u8]> {
        let lane = self.lanes.iter().flatten().find(|lane| lane.name == DB);
        Ok(&lane.context("no lane holds the database")?.database)
    }
}

/// Which databases an object has, by replaying its log as [`Replay`] does,
/// but without what they hold: of a snapshot only the header is read, and of a
/// frame at most [`FRAME_LIMIT`] bytes are kept.
#[derive(Debug)]
pub struct Lanes {
    /// The session and sequence of the next frame.
    next: (u32, u32),
    /// For each lane by number, whether it is the object's own database, or
    /// `None` for a number freed.
    own: Vec<Option<bool>>,
    /// As in [`Replay`].
    skipped: Option<(u32, u32)>,
    /// How many more bytes may be unpacked.
    left: u64,
}

impl Lanes {
    pub fn new(session: u32) -> Self {
        Self::within(session, LANES_LIMIT)
    }

    /// [`Lanes::new`], with at most `limit` bytes unpacked from all files.
    pub fn within(session: u32, limit: u64) -> Self {
        Self {
            next: (session, 0),
            own: Vec::new(),
            skipped: None,
            left: limit,
        }
    }

    /// Applies the next file of the session's [`plan`], whose gzipped bytes
    /// are `body`.
    pub fn apply(&mut self, file: File, body: impl Read) -> anyhow::Result<()> {
        let mut body = Bounded {
            body: flate2::read::GzDecoder::new(body),
            left: self.left,
        };
        let applied = match file.snapshot {
            true => self.snapshot(file, &mut body),
            false => self.batch(file, &mut body),
        };
        self.left = body.left;
        applied.with_context(|| file.key())
    }

    /// Whether any but the object's own database is left, now that the whole
    /// plan is applied: a facet's.
    pub fn facets(&self) -> anyhow::Result<bool> {
        if let Some(end) = self.skipped.filter(|end| self.next < *end) {
            bail!("the log is missing frames before {}", end.1);
        }
        Ok(self.own.contains(&Some(false)))
    }

    fn snapshot(&mut self, file: File, body: &mut impl Read) -> anyhow::Result<()> {
        let mut bounded = options();
        bounded.traversal_limit_in_words(Some(HEADER_LIMIT));
        let message = capnp::serialize::read_message(body, bounded)?;
        let header = message.get_root::<snapshot_header::Reader>()?;
        self.next = (header.get_session(), header.get_frame());
        ensure!(
            self.next == (file.session, file.frame),
            "it is another snapshot's"
        );
        self.own.clear();
        for lane in header.get_lanes()? {
            self.own.push(match lane.which()? {
                snapshot_header::lane::Deleted(()) => None,
                snapshot_header::lane::Sqlite(_) => Some(lane.get_name()?.to_str()? == DB),
                _ => bail!("a lane of a kind workerd does not write"),
            });
        }
        Ok(())
    }

    fn batch(&mut self, file: File, body: &mut impl Read) -> anyhow::Result<()> {
        let end = (file.session, file.frame);
        let mut run = None;
        // To the end, where the decoder checks the checksum.
        while let Some(head) = frame_head(body)? {
            let message = capnp::serialize::read_message(&mut &head[..], options())?;
            let frame = message.get_root::<frame::Reader>()?;
            let Some(applies) = applies(frame, file, &mut self.next, &mut run)? else {
                self.skipped = self.skipped.max(Some(end));
                return Ok(());
            };
            if applies {
                self.frame(frame)?;
            }
        }
        ensure!(self.next >= end, "a batch shorter than its name says");
        Ok(())
    }

    fn live(&self, number: u32) -> anyhow::Result<()> {
        let live = self.own.get(number as usize).is_some_and(Option::is_some);
        ensure!(live, "a frame on lane {number}, which is not live");
        Ok(())
    }

    fn create(&mut self, number: u32, name: capnp::text::Reader) -> anyhow::Result<()> {
        let number = number as usize;
        if number == self.own.len() {
            ensure!(number < MAX_LANES, "it has too many lanes");
            self.own.push(None);
        }
        let free = self.own.get(number).is_some_and(Option::is_none);
        ensure!(free, "a new lane at a number that is not free");
        self.own[number] = Some(name.to_str()? == DB);
        Ok(())
    }

    fn frame(&mut self, frame: frame::Reader) -> anyhow::Result<()> {
        let number = frame.get_lane();
        match frame.which()? {
            frame::NewLane(lane) => {
                let lane = lane?;
                ensure!(
                    matches!(lane.which()?, lane_description::SqlitePages(())),
                    "a lane of a kind workerd does not write"
                );
                self.create(number, lane.get_name()?)
            }
            frame::CloneLane(lane) => {
                self.live(lane.get_from())?;
                self.create(number, lane.get_name()?)
            }
            frame::DeleteLane(()) => {
                self.live(number)?;
                self.own[number as usize] = None;
                Ok(())
            }
            frame::Initialize(_) | frame::Pages(_) => self.live(number),
            _ => bail!("a frame of a kind workerd does not write"),
        }
    }
}

/// A reader that fails once more than `left` bytes came out of it.
struct Bounded<R> {
    body: R,
    left: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let read = self.body.read(into)?;
        let left = self.left.checked_sub(read as u64);
        self.left = left.ok_or_else(|| std::io::Error::other("the log unpacks to too much"))?;
        Ok(read)
    }
}

/// The next message of `frames`, `None` at their end: whole up to
/// [`FRAME_LIMIT`], and of a larger one only the start of its first segment,
/// where `capnp` puts the root with its numbers. The pages that make it large
/// lie behind, so reading them is an error.
fn frame_head(frames: &mut impl Read) -> anyhow::Result<Option<Vec<u8>>> {
    let mut first = Vec::new();
    frames.by_ref().take(8).read_to_end(&mut first)?;
    if first.is_empty() {
        return Ok(None);
    }
    let word = |bytes: &[u8]| {
        let bytes = bytes.first_chunk().context("a frame cut short")?;
        anyhow::Ok(u32::from_le_bytes(*bytes))
    };
    let more = word(&first)?;
    ensure!(more < SEGMENTS, "a frame of too many segments");
    // The sizes of the other segments, and padding to a whole word.
    let sizes = u64::from(more.next_multiple_of(2)) * 4;
    let mut table = first;
    frames.by_ref().take(sizes).read_to_end(&mut table)?;
    ensure!(table.len() as u64 == 8 + sizes, "a frame cut short");
    let mut size = 0;
    for segment in (table[4..].as_chunks().0.iter()).take(more as usize + 1) {
        size += u64::from(u32::from_le_bytes(*segment)) * 8;
    }
    if size > FRAME_LIMIT {
        let kept = (u64::from(word(&table[4..])?) * 8).min(FRAME_LIMIT);
        table = [0, (kept / 8) as u32].map(u32::to_le_bytes).concat();
        frames.by_ref().take(kept).read_to_end(&mut table)?;
        ensure!(table.len() as u64 == 8 + kept, "a frame cut short");
        let skipped = std::io::copy(&mut frames.take(size - kept), &mut std::io::sink())?;
        ensure!(skipped == size - kept, "a frame cut short");
        return Ok(Some(table));
    }
    let start = table.len() as u64;
    frames.take(size).read_to_end(&mut table)?;
    ensure!(table.len() as u64 == start + size, "a frame cut short");
    Ok(Some(table))
}
