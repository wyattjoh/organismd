//! An object's log in the bucket, as workerd's `cluster/log.rs` writes and
//! reads it (1.20261229.1; `src/workerd/frames.capnp` is its schema). Only
//! what a conversion needs of it: the names, and snapshots.
//!
//! Under the object, each file gzipped: `snapshot/<session>/<frame>`, the
//! whole state, and `log/<session>/<end>`, the frames after it. Numbers are
//! length-prefixed hex, sessions and snapshot frames descending.

use std::io::{Read, Write as _};

use anyhow::{Context as _, bail, ensure};

use crate::frames_capnp::{SnapshotJustification, snapshot_header};

/// The lane of an object's own database.
pub const DB: &str = "db";

/// One file of a session's log: a batch up to frame `frame`, or a snapshot
/// the log continues from at `frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// An object's state, replayed from its log. A snapshot sets it whole; the
/// batches after it, which nothing here reads yet, change its lanes by
/// number and move `next` on.
#[derive(Debug, Default)]
pub struct Replay {
    /// The session and sequence of the next frame.
    pub next: (u32, u32),
    /// Each lane by number, `None` for a number freed.
    pub lanes: Vec<Option<Lane>>,
}

impl Replay {
    /// The state the snapshot `file`, gzipped, holds.
    pub fn snapshot(file: &[u8]) -> anyhow::Result<Self> {
        let mut file = flate2::read::GzDecoder::new(file);
        // The bound workerd reads with.
        let mut options = capnp::message::ReaderOptions::new();
        options.traversal_limit_in_words(Some(1 << 27));
        let message = capnp::serialize::read_message(&mut file, options)?;
        let header = message.get_root::<snapshot_header::Reader>()?;
        let mut lanes = Vec::new();
        for lane in header.get_lanes()? {
            lanes.push(match lane.which()? {
                snapshot_header::lane::Deleted(()) => None,
                snapshot_header::lane::Sqlite(sqlite) => {
                    let size = sqlite.get_database_size();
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
        // Read to the end, where the decoder checks the checksum.
        let rest = std::io::copy(&mut file, &mut std::io::sink())?;
        ensure!(rest == 0, "a snapshot longer than its lanes");
        Ok(Self {
            next: (header.get_session(), header.get_frame()),
            lanes,
        })
    }

    /// The object's own database.
    pub fn database(&self) -> anyhow::Result<&[u8]> {
        let lane = self.lanes.iter().flatten().find(|lane| lane.name == DB);
        Ok(&lane.context("no lane holds the database")?.database)
    }
}
