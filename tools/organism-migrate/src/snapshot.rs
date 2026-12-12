use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use anyhow::{Result, ensure};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use sha2::{Digest as _, Sha256};

use crate::snapshot_capnp::{SnapshotJustification, snapshot_header};

// An unowned, opened session 1 at frame 0. Descending hex from cluster/log.rs.
pub const KEY: &str = "snapshot/ze/zf";
pub const EPOCH: u32 = 1;

pub fn write(path: &Path, out: &Path) -> Result<(u64, String)> {
    let mut db = File::open(path)?;
    let size = db.metadata()?.len();
    let mut message = capnp::message::Builder::new_default();
    let mut header = message.init_root::<snapshot_header::Builder>();
    header.set_session(EPOCH);
    header.set_justification(SnapshotJustification::ColdStartMitigation);
    let mut lanes = header.init_lanes(1);
    let mut lane = lanes.reborrow().get(0);
    lane.set_name("db");
    lane.init_sqlite().set_database_size(size);
    let mut gzip = GzEncoder::new(File::create(out)?, Compression::fast());
    capnp::serialize::write_message(&mut gzip, &message)?;
    let mut digest = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let count = db.read(&mut buf)?;
        if count == 0 {
            break;
        }
        digest.update(&buf[..count]);
        gzip.write_all(&buf[..count])?;
    }
    gzip.finish()?;
    Ok((size, format!("{:x}", digest.finalize())))
}

pub fn verify(gzip: &[u8], size: u64, checksum: &str) -> Result<()> {
    let mut decoded = GzDecoder::new(Cursor::new(gzip));
    let message = capnp::serialize::read_message(
        &mut decoded,
        capnp::message::ReaderOptions {
            traversal_limit_in_words: Some(4096),
            nesting_limit: 8,
        },
    )?;
    let header = message.get_root::<snapshot_header::Reader>()?;
    ensure!(
        header.get_session() == EPOCH
            && header.get_frame() == 0
            && header.get_log_bytes_since_last_snapshot() == 0
            && header.get_continue_from_session() == u32::MAX
            && header.get_continue_from_sequence() == 0
            && header.get_justification()? == SnapshotJustification::ColdStartMitigation,
        "snapshot header does not match the imported session"
    );
    let lanes = header.get_lanes()?;
    ensure!(
        lanes.len() == 1,
        "snapshot must have exactly one database lane"
    );
    let lane = lanes.get(0);
    ensure!(
        lane.get_name()? == "db",
        "snapshot has the wrong database lane"
    );
    let snapshot_header::lane::Sqlite(sqlite) = lane.which()? else {
        anyhow::bail!("snapshot lane is not SQLite");
    };
    ensure!(
        sqlite.get_database_size() == size
            && sqlite.get_wal_size() == 0
            && sqlite.get_wal_base_offset() == 0
            && sqlite.get_wal_shift_offset() == 0,
        "snapshot database size or WAL metadata does not match"
    );
    let mut hash = Sha256::new();
    let mut reader = (&mut decoded).take(size);
    let mut buf = [0; 65536];
    loop {
        let count = reader.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hash.update(&buf[..count]);
    }
    ensure!(
        reader.limit() == 0 && format!("{:x}", hash.finalize()) == checksum,
        "snapshot database checksum mismatch"
    );
    ensure!(
        decoded.read(&mut buf[..1])? == 0,
        "unexpected trailing snapshot data"
    );
    ensure!(
        decoded.into_inner().position() == gzip.len() as u64,
        "unexpected trailing gzip data"
    );
    Ok(())
}
