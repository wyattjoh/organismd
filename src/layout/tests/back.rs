use super::super::back::{Plan, Report, Run, convert_in, inspect_in, replay_index};
use super::super::log::File;
use super::*;
use crate::frames_capnp::{frame, snapshot_header};

/// Entries that way backs write are under this node.
const NOBODY: &str = "shop/v1/alarms/00000000000000000000000000000000";

/// What a frame does.
pub(super) enum Change<'a> {
    New(&'a str),
    NewJournal(&'a str),
    Clone(&'a str, u32),
    Delete,
    Initialize(&'a [u8]),
    /// The first commit's sequence, the database's size in pages, and pages.
    Pages(u32, u32, Vec<(u32, &'a [u8])>),
    Write,
}

/// One frame as workerd's `frame_at` writes it.
pub(super) fn frame(session: u32, sequence: u32, lane: u32, change: Change) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let mut frame = message.init_root::<frame::Builder>();
    frame.set_session(session);
    frame.set_sequence(sequence);
    frame.set_lane(lane);
    match change {
        Change::New(name) => {
            let mut lane = frame.init_new_lane();
            lane.set_name(name);
            lane.set_sqlite_pages(());
        }
        Change::NewJournal(name) => {
            let mut lane = frame.init_new_lane();
            lane.set_name(name);
            lane.set_journal(());
        }
        Change::Clone(name, from) => {
            let mut lane = frame.init_clone_lane();
            lane.set_name(name);
            lane.set_from(from);
        }
        Change::Delete => frame.set_delete_lane(()),
        Change::Initialize(image) => frame.set_initialize(image),
        Change::Pages(first, commit, pages) => {
            let mut group = frame.init_pages();
            group.set_first(first);
            group.set_commit(commit);
            let mut list = group.init_list(pages.len() as u32);
            for (i, (number, data)) in pages.into_iter().enumerate() {
                let mut page = list.reborrow().get(i as u32);
                page.set_number(number);
                page.set_data(data);
            }
        }
        Change::Write => frame.init_write().set_data(b"wal"),
    }
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).unwrap();
    bytes
}

pub(super) fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// Session 1's batch up to frame `end`.
pub(super) fn batch(end: u32, frames: &[Vec<u8>]) -> (File, Vec<u8>) {
    let file = File {
        snapshot: false,
        session: 1,
        frame: end,
    };
    (file, gzip(&frames.concat()))
}

/// Session 1's snapshot at frame `at`.
fn snapshot(at: u32, database: &[u8]) -> (File, Vec<u8>) {
    let file = File {
        snapshot: true,
        session: 1,
        frame: at,
    };
    (file, log::snapshot(file, database).unwrap())
}

pub(super) fn page(byte: u8) -> Vec<u8> {
    vec![byte; 512]
}

/// A database of one page for each of `bytes`.
fn pages(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().flat_map(|byte| page(*byte)).collect()
}

/// The database that session 1's `files` replay to, as workerd plans them.
fn replayed(files: &[(File, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
    let plan = log::plan(&files.iter().map(|(file, _)| *file).collect::<Vec<_>>());
    let body = |file: File| (files.iter().find(|(other, _)| *other == file)).unwrap();
    let files: Vec<_> = plan.into_iter().map(|file| body(file).clone()).collect();
    Ok(log::replay(1, &files)?.database()?.to_vec())
}

fn replay_error(files: &[(File, Vec<u8>)]) -> String {
    format!("{:#}", replayed(files).unwrap_err())
}

#[test]
fn batches_overwrite_grow_and_shrink_the_database() {
    let (a, b, c, d) = (page(1), page(2), page(3), page(4));
    let first = batch(
        3,
        &[
            frame(1, 0, 0, Change::New("db")),
            frame(1, 2, 0, Change::Pages(1, 2, vec![(1, &a), (2, &b)])),
        ],
    );
    assert_eq!(
        replayed(std::slice::from_ref(&first)).unwrap(),
        pages(&[1, 2])
    );
    // Page 3 of 4 was never written.
    let grown = batch(
        4,
        &[frame(1, 3, 0, Change::Pages(3, 4, vec![(1, &c), (4, &d)]))],
    );
    let files = [first.clone(), grown.clone()];
    assert_eq!(replayed(&files).unwrap(), pages(&[3, 2, 0, 4]));
    // A page past the end goes, and no pages leave the size alone.
    let shrunk = batch(
        6,
        &[
            frame(1, 4, 0, Change::Pages(4, 1, vec![(1, &a), (3, &b)])),
            frame(1, 5, 0, Change::Pages(5, 9, vec![])),
        ],
    );
    assert_eq!(replayed(&[first, shrunk, grown]).unwrap(), pages(&[1]));
}

#[test]
fn a_lane_is_made_replaced_and_deleted() {
    let (a, b) = (page(1), page(2));
    let file = batch(
        8,
        &[
            frame(1, 0, 0, Change::New("old")),
            frame(1, 1, 0, Change::Initialize(&pages(&[7, 7]))),
            frame(1, 2, 0, Change::Initialize(&a)),
            frame(1, 3, 0, Change::Delete),
            frame(1, 4, 0, Change::New("db")),
            // A run of commits.
            frame(1, 6, 0, Change::Pages(5, 1, vec![(1, &b)])),
            frame(1, 7, 0, Change::Pages(7, 2, vec![(2, &a)])),
        ],
    );
    let replay = log::replay(1, &[file]).unwrap();
    let lane = |name: &str, database| {
        let name = name.to_string();
        Some(log::Lane { name, database })
    };
    assert_eq!(replay.next, (1, 8));
    assert_eq!(replay.lanes, [lane("db", pages(&[2, 1]))]);
}

/// An App can write its Prefix, and each lane would hold a whole database.
#[test]
fn a_new_second_lane_is_refused_at_once() {
    let made = frame(1, 0, 0, Change::New("db"));
    let second = frame(1, 1, 1, Change::New("a/db"));
    let gone = frame(1, 2, 1, Change::Delete);
    let error = replay_error(&[batch(3, &[made, second, gone])]);
    assert!(error.contains("other databases"), "{error}");
}

#[test]
fn a_cloned_second_lane_is_refused_at_once() {
    let made = frame(1, 0, 0, Change::New("db"));
    let second = frame(1, 1, 1, Change::Clone("copy", 0));
    let gone = frame(1, 2, 1, Change::Delete);
    let error = replay_error(&[batch(3, &[made, second, gone])]);
    assert!(error.contains("other databases"), "{error}");
}

/// Session 1's snapshot at frame 4 with a lane for each of `lanes`: its name
/// and the size its header claims. `databases` follow.
fn snapshot_of(lanes: &[(&str, u64)], databases: &[u8]) -> (File, Vec<u8>) {
    let mut message = capnp::message::Builder::new_default();
    let mut header = message.init_root::<snapshot_header::Builder>();
    header.set_session(1);
    header.set_frame(4);
    let mut list = header.init_lanes(lanes.len() as u32);
    for (i, (name, size)) in lanes.iter().enumerate() {
        let mut lane = list.reborrow().get(i as u32);
        lane.set_name(*name);
        lane.init_sqlite().set_database_size(*size);
    }
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).unwrap();
    bytes.extend_from_slice(databases);
    (snapshot(4, &[]).0, gzip(&bytes))
}

#[test]
fn a_second_lane_in_a_snapshot_is_refused_before_it_is_read() {
    // The second one's database is missing, which reading it would find.
    let error = replay_error(&[snapshot_of(&[("db", 512), ("a/db", 512)], &page(1))]);
    assert!(error.contains("other databases"), "{error}");
}

#[test]
fn a_snapshots_size_is_checked_before_its_database_is_read() {
    for size in [log::LIMIT + 1, u64::MAX] {
        let error = replay_error(&[snapshot_of(&[("db", size)], &page(1))]);
        assert!(error.contains("over the limit"), "{error}");
    }
}

#[test]
fn all_files_together_unpack_to_no_more_than_the_limit() {
    let image = vec![0; 40_000];
    let start = snapshot(1, &image);
    let more = |end: u32| {
        let first = frame(1, end - 1, 0, Change::Initialize(&image));
        batch(end, &[first])
    };
    let files = [start, more(2), more(3)];
    assert!(log::replay_within(1, &files, 121_000).is_ok());
    for limit in [30_000, 70_000, 110_000] {
        let error = log::replay_within(1, &files, limit).unwrap_err();
        assert!(format!("{error:#}").contains("over the limit"), "{error:#}");
    }
}

#[test]
fn a_database_that_shrinks_and_grows_again_counts_each_time() {
    let one = page(1);
    let sizes = [100, 1, 100, 1, 100];
    let changes = (1..).zip(sizes).map(|(sequence, pages)| {
        let change = Change::Pages(sequence, pages, vec![(1, &one)]);
        frame(1, sequence, 0, change)
    });
    let frames: Vec<_> = [frame(1, 0, 0, Change::New("db"))]
        .into_iter()
        .chain(changes)
        .collect();
    let files = [batch(6, &frames)];
    // Three times 100 pages of 512 bytes.
    assert!(log::replay_within(1, &files, 160_000).is_ok());
    let error = log::replay_within(1, &files, 120_000).unwrap_err();
    assert!(format!("{error:#}").contains("over the limit"), "{error:#}");
}

#[tokio::test]
async fn an_index_larger_than_the_limit_is_refused_before_any_is_read() {
    let store = newer().await;
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let prefix = Store::new(&store, "shop", &fence, &stop).to(1);
    let mut listed = Vec::new();
    let list = prefix.list(INDEX, |key, size| listed.push((key.to_string(), size)));
    list.await.unwrap();
    let size = |key: &str| {
        let key = key.strip_prefix("shop/v1/").unwrap();
        listed.iter().find(|(other, _)| other == key).unwrap().1
    };
    let total = size(INDEX_START) + size(INDEX_LOG);
    let error = replay_index(&prefix, 3, &listed, total - 1).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    assert!(error.to_string().contains("over the limit"), "{error}");
    assert_eq!(prefix.requests().get, 0);

    // One that grew since it was listed.
    let grown = listed.iter().map(|(key, size)| (key.clone(), size - 1));
    let error = replay_index(&prefix, 3, &grown.collect::<Vec<_>>(), log::LIMIT).await;
    assert!(matches!(error, Err(Error::Refused(_))), "{error:?}");
}

/// The file of a database made by `statements`.
fn made_by(statements: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made.sqlite");
    let made = rusqlite::Connection::open(&path).unwrap();
    made.execute_batch(statements).unwrap();
    drop(made);
    std::fs::read(path).unwrap()
}

#[test]
fn an_index_with_rows_larger_than_the_limit_is_refused() {
    let name = vec![0; 100_000];
    let large = [
        row("ns", "a", 1, Some(&name)),
        row("ns", "b", 1, Some(&name)),
    ];
    let large = alarms::database(&large).unwrap();
    assert_eq!(alarms::rows_within(&large, 201_000).unwrap().len(), 2);
    let error = alarms::rows_within(&large, 150_000).unwrap_err();
    assert!(error.to_string().contains("over the limit"), "{error}");
}

#[test]
fn an_index_that_keeps_sqlite_busy_is_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let limit = std::time::Duration::from_millis(50);
    let busy = alarms::open(&dir.path().join("busy.sqlite"), limit).unwrap();
    let count = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)
        SELECT count(*) FROM n";
    let error = busy.query_row(count, (), |row| row.get::<_, i64>(0));
    let error = anyhow::Error::from(error.unwrap_err());
    assert!(error.to_string().contains("interrupted"), "{error}");
    assert!(!alarms::is_local(&error));
}

/// One step of SQLite can take minutes on what a schema computes, and it looks
/// at its deadline only between two. So no other schema than workerd's gets
/// to run.
#[test]
fn an_index_with_a_schema_of_its_own_is_refused_at_once() {
    let slow = "instr(printf('%.*c', 1000000, 'a'), printf('%.*c', 500000, 'a') || 'b')";
    let table = |name: &str, more: &str| {
        format!(
            "PRAGMA ignore_check_constraints = ON;
            CREATE TABLE cluster_alarms (namespace TEXT NOT NULL, actor TEXT NOT NULL,
                due_ms INTEGER NOT NULL, name BLOB {name}, epoch INTEGER NOT NULL {more});
            INSERT INTO cluster_alarms (namespace, actor, due_ms, epoch)
                VALUES ('ns', 'a', 1, 1);"
        )
    };
    let own = alarms::SCHEMA.concat();
    let many: String = (0..500)
        .map(|n| format!("CREATE TABLE t{n} (id);"))
        .collect();
    let long = format!("CREATE TABLE other (id DEFAULT '{}');", "x".repeat(100_000));
    for (what, statements) in [
        ("a computed column", table(&format!("AS ({slow})"), "")),
        ("a CHECK", table("", &format!(", CHECK ({slow} = 0)"))),
        ("a huge computed value", table("AS (zeroblob(2000000))", "")),
        (
            "a view",
            format!("CREATE VIEW cluster_alarms AS SELECT {slow} AS namespace;"),
        ),
        ("one more table", format!("{own} CREATE TABLE other (id);")),
        (
            "a trigger",
            "CREATE TABLE cluster_alarms (id);
            CREATE TRIGGER other AFTER INSERT ON cluster_alarms BEGIN SELECT 1; END;"
                .into(),
        ),
        (
            "an index of another kind",
            format!(
                "{} CREATE INDEX cluster_alarms_due ON cluster_alarms (due_ms + 1);",
                alarms::SCHEMA[0]
            ),
        ),
        ("a long statement", long),
        ("many tables", many),
    ] {
        let database = made_by(&statements);
        for read in [alarms::sound_rows, alarms::rows] {
            let started = std::time::Instant::now();
            let error = read(&database).expect_err(what);
            let took = started.elapsed();
            assert!(took < std::time::Duration::from_secs(2), "{what}: {took:?}");
            assert_eq!(error.to_string(), "its schema is not workerd's", "{what}");
            assert!(!alarms::is_local(&error), "{what}");
        }
    }
}

#[test]
fn an_index_does_not_choose_how_much_memory_sqlite_keeps() {
    let mut database = alarms::database(&[row("ns", "a", 1, None)]).unwrap();
    // The header's default cache size, in pages.
    database[48..52].copy_from_slice(&i32::MAX.to_be_bytes());
    let (_dir, connection) = alarms::open_copy(&database).unwrap();
    let cache = connection.query_row("PRAGMA cache_size", (), |row| row.get(0));
    assert_eq!(cache, Ok(-65_536));
}

/// workerd creates the table and its indexes one after the other.
#[test]
fn an_index_whose_schema_was_cut_short_is_read() {
    for made in 0..=alarms::SCHEMA.len() {
        let database = made_by(&format!(
            "CREATE TABLE gone (id); DROP TABLE gone; {}",
            alarms::SCHEMA[..made].concat()
        ));
        assert_eq!(alarms::sound_rows(&database).unwrap(), [], "{made}");
    }
}

#[test]
fn frames_already_applied_are_skipped() {
    let (a, b, c) = (page(1), page(2), page(3));
    let start = snapshot(4, &pages(&[1, 1]));
    // It starts before the snapshot: frame 3 is in it, 4 is not.
    let across = batch(
        5,
        &[
            frame(1, 3, 0, Change::Pages(2, 1, vec![(1, &c)])),
            frame(1, 4, 0, Change::Pages(4, 2, vec![(2, &b)])),
        ],
    );
    let files = [start.clone(), across.clone()];
    assert_eq!(replayed(&files).unwrap(), pages(&[1, 2]));
    // Frames merged across the snapshot apply whole, for every lane.
    let merged = batch(
        6,
        &[frame(1, 5, 0, Change::Pages(2, 2, vec![(1, &c), (2, &a)]))],
    );
    let files = [start.clone(), across, merged];
    assert_eq!(replayed(&files).unwrap(), pages(&[3, 1]));
    // Neither an older snapshot nor a batch up to the newest is read.
    let ignored = [
        (snapshot(1, &a).0, b"none".to_vec()),
        (batch(4, &[]).0, b"none".to_vec()),
        start,
    ];
    assert_eq!(replayed(&ignored).unwrap(), pages(&[1, 1]));
}

#[test]
fn a_gap_is_an_error_unless_a_later_batch_covers_it() {
    let (a, b) = (page(1), page(2));
    let start = snapshot(2, &pages(&[0]));
    let past = batch(5, &[frame(1, 4, 0, Change::Pages(4, 1, vec![(1, &a)]))]);
    let files = [start.clone(), past.clone()];
    assert!(replay_error(&files).contains("missing frames"));
    let wider = batch(6, &[frame(1, 5, 0, Change::Pages(2, 1, vec![(1, &b)]))]);
    let files = [start.clone(), past.clone(), wider];
    assert_eq!(replayed(&files).unwrap(), pages(&[2]));
    // A wider one that doesn't reach the skipped one's end.
    let hole = batch(
        4,
        &[
            frame(1, 2, 0, Change::Pages(2, 1, vec![(1, &a)])),
            frame(1, 3, 0, Change::Pages(3, 1, vec![(1, &a)])),
        ],
    );
    assert_eq!(
        replayed(&[start.clone(), hole, past.clone()]).unwrap(),
        pages(&[1])
    );
    // Within a batch, and before the first of a session without a snapshot.
    let within = batch(
        6,
        &[
            frame(1, 2, 0, Change::Pages(2, 1, vec![(1, &a)])),
            frame(1, 5, 0, Change::Pages(5, 1, vec![(1, &a)])),
        ],
    );
    assert!(replay_error(&[start, within]).contains("missing frames"));
    assert!(replay_error(&[past]).contains("missing frames"));
}

#[test]
fn an_empty_log_holds_nothing() {
    let none: [(File, Vec<u8>); 0] = [];
    let replay = log::replay(3, &none).unwrap();
    assert_eq!((replay.next, replay.lanes), ((3, 0), vec![]));
}

#[test]
fn a_file_workerd_never_writes_is_an_error() {
    let a = page(1);
    let odd = vec![1; 700];
    let made = || frame(1, 0, 0, Change::New("db"));
    let wrote = |change| batch(2, &[made(), frame(1, 1, 0, change)]);
    for (file, reason) in [
        (wrote(Change::Write), "a frame of a kind"),
        (wrote(Change::New("again")), "not free"),
        (wrote(Change::Pages(1, 1, vec![(0, &a)])), "numbered 0"),
        (wrote(Change::Pages(1, 1, vec![(1, &odd)])), "700 bytes"),
        (
            wrote(Change::Pages(1, 2, vec![(1, &a), (2, &a[..256])])),
            "different sizes",
        ),
        (
            wrote(Change::Pages(1, u32::MAX, vec![(1, &a)])),
            "over the limit",
        ),
        (
            wrote(Change::Pages(2, 1, vec![(1, &a)])),
            "outside its batch",
        ),
        (wrote(Change::Clone("copy", 5)), "not live"),
        (
            batch(1, &[frame(1, 0, 0, Change::NewJournal("db"))]),
            "a lane of a kind",
        ),
        (batch(1, &[frame(1, 0, 3, Change::New("db"))]), "not free"),
        (batch(1, &[frame(1, 0, 0, Change::Delete)]), "not live"),
        (
            batch(1, &[frame(2, 0, 0, Change::New("db"))]),
            "another session",
        ),
        (batch(3, &[made()]), "shorter than its name"),
        (batch(1, &[]), "shorter than its name"),
        ((snapshot(4, &a).0, snapshot(5, &a).1), "another snapshot's"),
    ] {
        let error = replay_error(&[file]);
        assert!(error.contains(reason), "{reason}: {error}");
    }
    let (file, whole) = wrote(Change::Pages(1, 1, vec![(1, &a)]));
    assert_eq!(replayed(&[(file, whole.clone())]).unwrap(), a);
    for damaged in [
        whole[..whole.len() - 3].to_vec(),
        whole[..whole.len() / 2].to_vec(),
        b"no gzip".to_vec(),
        Vec::new(),
        {
            let mut whole = whole.clone();
            let checksum = whole.len() - 6;
            whole[checksum] ^= 1;
            whole
        },
        gzip(b"no frame"),
    ] {
        assert!(replayed(&[(file, damaged)]).is_err());
    }
}

#[test]
fn a_files_key_is_read_as_workerd_wrote_it() {
    for snapshot in [true, false] {
        let file = File {
            snapshot,
            session: 18,
            frame: 300,
        };
        assert_eq!(File::parse(&file.key()), Some(file));
    }
    for key in [
        "leader.json",
        "log/ze",
        "log/ze/a1/more",
        "log/ze/zf",
        "snapshot/ze/a1",
        "other/ze/a1",
        // A session of more than 32 bits.
        "log/reffffffff/a1",
    ] {
        assert_eq!(File::parse(key), None, "{key}");
    }
}

#[test]
fn a_full_disk_is_not_taken_for_a_damaged_index() {
    let sqlite = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
    for code in [
        rusqlite::ffi::SQLITE_FULL,
        rusqlite::ffi::SQLITE_CANTOPEN,
        rusqlite::ffi::SQLITE_IOERR,
    ] {
        assert!(alarms::is_local(&sqlite(code).into()), "{code}");
    }
    assert!(!alarms::is_local(
        &sqlite(rusqlite::ffi::SQLITE_NOTADB).into()
    ));
    assert!(!alarms::is_local(&anyhow::anyhow!("damaged")));
}

/// The indexes that workerd 1.20261229.1 left, see their README.
#[test]
fn an_index_that_workerd_wrote_replays_to_the_alarms_it_took() {
    #[derive(Deserialize)]
    struct Expected {
        armed: Vec<Armed>,
    }
    #[derive(Deserialize)]
    struct Armed {
        actor: String,
        due_ms: i64,
        name: Option<String>,
    }
    fn files(root: &std::path::Path, dir: &std::path::Path, found: &mut Vec<(File, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().to_str().unwrap();
            if path.is_dir() {
                files(root, &path, found);
            } else if let Some(file) = File::parse(key) {
                found.push((file, std::fs::read(&path).unwrap()));
            }
        }
    }
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/layout/tests");
    for (index, sessions) in [("stopped", 1), ("killed", 2)] {
        let dir = fixtures.join("alarm-index").join(index);
        let leader = std::fs::read(dir.join("leader.json")).unwrap();
        let session = serde_json::from_slice::<Record>(&leader).unwrap().from as u32;
        assert_eq!(session, sessions);
        let mut found = Vec::new();
        files(&dir, &dir, &mut found);
        found.retain(|(file, _)| file.session == session);
        let plan = log::plan(&found.iter().map(|(file, _)| *file).collect::<Vec<_>>());
        assert!(plan[0].snapshot && plan.len() > 3, "{plan:?}");
        found.retain(|(file, _)| plan.contains(file));
        found.sort_by_key(|(file, _)| plan.iter().position(|other| other == file));
        let replay = log::replay(session, &found).unwrap();
        let rows = alarms::sound_rows(replay.database().unwrap()).unwrap();

        let expected = std::fs::read(dir.join("expected.json")).unwrap();
        let expected: Expected = serde_json::from_slice(&expected).unwrap();
        assert!(expected.armed.len() > 70);
        let rows: Vec<_> = (rows.into_iter())
            .map(|row| (row.id.1, row.due_ms, row.name))
            .collect();
        let mut armed: Vec<_> = (expected.armed.into_iter())
            .map(|alarm| {
                (
                    alarm.actor,
                    alarm.due_ms,
                    alarm.name.map(String::into_bytes),
                )
            })
            .collect();
        armed.sort();
        assert_eq!(rows, armed, "{index}");

        // Without any one of its batches but the last, it is no index.
        for missing in 1..found.len() - 1 {
            let mut files = found.clone();
            files.remove(missing);
            assert!(log::replay(session, &files).is_err(), "{index} {missing}");
        }
    }
}

fn row(namespace: &str, actor: &str, due_ms: i64, name: Option<&[u8]>) -> Row {
    Row {
        id: (namespace.into(), actor.into()),
        due_ms,
        name: name.map(<[u8]>::to_vec),
        epoch: 1,
    }
}

/// The batch up to frame 3 of the index's session 3, which replaces every
/// page by those of `rows`.
fn index_batch(rows: &[Row]) -> Vec<u8> {
    let database = alarms::database(rows).unwrap();
    let pages: Vec<_> = (1..).zip(database.chunks(4096)).collect();
    let count = pages.len() as u32;
    gzip(&frame(3, 2, 0, Change::Pages(0, count, pages)))
}

const INDEX_LOG: &str = "shop/v1/system/alarms/log/zc/a3";
const INDEX_START: &str = "shop/v1/system/alarms/snapshot/zc/zf";

/// [`app`] converted, and used by workerd of layout 2 since.
async fn newer() -> Arc<InMemory> {
    let store = app().await;
    run(&store, false).await.unwrap();
    let old = |alarm: &str| Path::from(format!("shop/v1/alarms/{alarm}"));
    store.delete(&old("n1/d2328/ns1/a/a1")).await.unwrap();
    put(&store, "shop/v1/do/ns1/a/leader.json", record(7, 7)).await;
    // It died while it opened this one.
    put(&store, "shop/v1/do/ns2/c/leader.json", record(8, 5)).await;
    // New since.
    put(&store, "shop/v1/do/ns2/d/leader.json", record(1, 1)).await;
    put(&store, "shop/v1/do/ns2/d/log/ze/a4", "frames of d").await;
    put(&store, LEADER, record(3, 3)).await;
    let first = alarms::database(&[row("ns1", "b", 1, None)]).unwrap();
    let file = File {
        snapshot: true,
        session: 3,
        frame: 0,
    };
    put(&store, INDEX_START, log::snapshot(file, &first).unwrap()).await;
    let rows = [
        row("ns1", "a", 500, Some("Zoë".as_bytes())),
        row("ns2", "ghost", 5, Some(b"ghost")),
        row("ns2", "d", 900, Some(&[0xff, 0])),
        row("ns2", "c", -4, None),
        row("ns7", "gone", 6, None),
    ];
    put(&store, INDEX_LOG, index_batch(&rows)).await;
    store
}

const OBJECTS: [&str; 4] = ["ns1/a", "ns1/b", "ns2/c", "ns2/d"];

/// What [`newer`]'s index says in layout 1.
fn entries() -> Vec<(String, Bytes)> {
    [
        ("c1f4/ns1/a/a1", &b"Zo\xc3\xab"[..]),
        ("a0/ns2/c/a2", b""),
        ("c384/ns2/d/a3", b"\xff\0"),
    ]
    .map(|(key, name)| (format!("{NOBODY}/{key}"), Bytes::from_static(name)))
    .into()
}

async fn planned(store: &dyn ObjectStore, run: Run) -> Result<Plan> {
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let store = Store::new(store, "shop", &fence, &stop).to(1);
    inspect_in(&store, run, &NO_WAIT).await
}

async fn returned(store: &dyn ObjectStore, plan: Plan) -> Result<Report> {
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    convert_in(&Store::new(store, "shop", &fence, &stop).to(1), plan).await
}

async fn back(store: &dyn ObjectStore, run: Run) -> Result<Report> {
    let plan = planned(store, run).await?;
    returned(store, plan).await
}

/// Asserts that `store` is refused for good for `reason`, and left as it was.
async fn assert_kept(store: &Arc<InMemory>, run: Run, reason: &str) {
    let before = dump(store).await;
    let faulty = Faulty::sound(store);
    let error = back(&faulty, run).await.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    let error = error.to_string();
    assert!(error.contains(reason), "{reason}: {error}");
    assert!(error.contains("to layout 1"), "{error}");
    assert_eq!(faulty.writes(), 0);
    assert_eq!(dump(store).await, before);
}

/// [`newer`]'s `dump` as it is in layout 1.
fn expected_back(mut dump: Dump) -> Dump {
    for id in OBJECTS {
        let record = dump.remove(&format!("shop/v1/do/{id}/leader.json"));
        dump.insert(format!("shop/v1/do/{id}/own.json"), record.unwrap());
    }
    dump.retain(|key, _| {
        !key.starts_with("shop/v1/alarms/") && !key.starts_with("shop/v1/system/")
    });
    dump.extend(entries());
    dump
}

/// The writes of the uncut run: 4 stale entries deleted and 3 written, two for
/// each object, and the index's 4 files.
const WRITES: usize = 19;

#[tokio::test]
async fn an_app_goes_back_and_the_rest_of_the_bucket_is_left_alone() {
    let store = newer().await;
    let expected = expected_back(dump(&store).await);
    let faulty = Faulty::sound(&store);
    let report = back(&faulty, Run::First).await.unwrap();
    assert_eq!(dump(&store).await, expected);
    assert_eq!((report.objects, report.without_record), (4, 1));
    assert_eq!((report.alarms, report.rows_left_out), (3, 2));
    assert_eq!((report.requests.put, report.requests.delete), (7, 12));
    assert_eq!(faulty.writes(), WRITES);
}

/// Cuts a run at each of its writes, and the run that follows at each of
/// its own, then lets a third finish.
#[tokio::test]
async fn a_way_back_cut_after_any_write_is_finished_by_the_next() {
    let original = newer().await;
    let records = dump(&original).await;
    let uncut = expected_back(records.clone());
    let nothing_is_lost = |dump: &Dump| {
        for id in OBJECTS {
            let leader = format!("shop/v1/do/{id}/leader.json");
            let record = Some(&records[&leader]);
            let own = dump.get(&format!("shop/v1/do/{id}/own.json"));
            assert!(own == record || dump.get(&leader) == record);
        }
        let index = [LEADER, INDEX_START, INDEX_LOG];
        let whole = index.iter().all(|key| dump.get(*key) == records.get(*key));
        let mut written = entries().into_iter();
        assert!(whole || written.all(|(key, name)| dump.get(&key) == Some(&name)));
    };
    for fault in [Fault::Lost, Fault::Landed] {
        let mut cuts = 0;
        for first in 1.. {
            let store = Arc::new(original.fork());
            let cut = back(&Faulty::new(&store, fault, first), Run::First).await;
            if cut.is_ok() {
                break;
            }
            cuts += 1;
            assert!(matches!(cut, Err(Error::Retry(_))), "{cut:?}");
            nothing_is_lost(&dump(&store).await);
            for second in 1.. {
                let store = Arc::new(store.fork());
                let cut = back(&Faulty::new(&store, fault, second), Run::Resumed).await;
                nothing_is_lost(&dump(&store).await);
                let whole = cut.is_ok();
                let report = match cut {
                    Ok(report) => report,
                    Err(error) => {
                        assert!(matches!(error, Error::Retry(_)), "{error:?}");
                        back(&store, Run::Resumed).await.unwrap()
                    }
                };
                assert_eq!((report.objects, report.alarms), (4, 3));
                let after = dump(&store).await;
                assert_eq!(after, uncut, "{fault:?} at {first}, then {second}");
                if whole {
                    break;
                }
            }
        }
        assert_eq!(cuts, WRITES);
    }
}

#[tokio::test]
async fn a_write_whose_answer_was_lost_counts_on_the_way_back() {
    let store = newer().await;
    let expected = expected_back(dump(&store).await);
    let faulty = Faulty::new(&store, Fault::Repeated, 1);
    back(&faulty, Run::First).await.unwrap();
    assert_eq!(dump(&store).await, expected);
}

#[tokio::test]
async fn a_write_the_store_only_claims_to_have_made_loses_nothing() {
    let original = newer().await;
    let expected = expected_back(dump(&original).await);
    for from in 1..=WRITES {
        let store = Arc::new(original.fork());
        let faulty = Faulty::new(&store, Fault::Dropped, from);
        let error = back(&faulty, Run::First).await;
        assert!(matches!(error, Err(Error::Retry(_))), "{from}: {error:?}");
        back(&store, Run::Resumed).await.unwrap();
        assert_eq!(dump(&store).await, expected, "{from}");
    }
}

#[tokio::test]
async fn records_that_layout_2_does_not_leave_are_refused() {
    let (own, leader) = ("shop/v1/do/ns1/b/own.json", "shop/v1/do/ns1/b/leader.json");
    for run in [Run::First, Run::Resumed] {
        for body in ["", "{}", "not json", r#"{"node":"n1","epoch":1}"#] {
            let store = newer().await;
            put(&store, leader, body).await;
            assert_kept(&store, run, "do/ns1/b/leader.json is no leader record").await;
        }
        let store = newer().await;
        put(&store, own, record(9, 9)).await;
        assert_kept(&store, run, "own.json differs").await;
        put(&store, own, RETIRED).await;
        store.delete(&Path::from(leader)).await.unwrap();
        assert_kept(&store, run, "leader.json is missing").await;
        put(&store, own, "{}").await;
        assert_kept(&store, run, "own.json is no owner record").await;
    }
    // Only a run cut short leaves a record in own.json alone.
    let store = newer().await;
    put(&store, "shop/v1/do/ns1/old/own.json", record(1, 1)).await;
    assert_kept(&store, Run::First, "an older workerd ran on it").await;
}

/// SQLite's messages quote the schema, which the App can write.
#[tokio::test]
async fn a_damaged_index_is_refused_without_a_word_from_its_database() {
    let whole = newer().await;
    let file = File {
        snapshot: true,
        session: 3,
        frame: 3,
    };
    let other = "its schema is not workerd's";
    let mut torn = made_by(&format!(
        "{} INSERT INTO cluster_alarms VALUES ('private', 'a', 1, NULL, 1, 0, NULL);",
        alarms::SCHEMA.concat()
    ));
    // The table's one page.
    torn[4096..4200].fill(0xee);
    for (database, reason) in [
        (made_by("CREATE TABLE private (a CHECK (a > 0));"), other),
        (
            made_by(
                "CREATE TABLE private (a);
                PRAGMA writable_schema = ON;
                UPDATE sqlite_schema SET sql = 'CREATE TABLE private (';",
            ),
            other,
        ),
        (torn, "its database is damaged"),
    ] {
        let snapshot = log::snapshot(file, &database).unwrap();
        let store = Arc::new(whole.fork());
        put(&store, "shop/v1/system/alarms/snapshot/zc/zc", snapshot).await;
        let error = back(&store, Run::First).await.unwrap_err();
        assert!(matches!(error, Error::Refused(_)), "{error:?}");
        let error = error.to_string();
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("private"), "{error}");
    }
}

#[tokio::test]
async fn an_index_that_cannot_be_read_whole_is_refused() {
    let whole = newer().await;
    let batch = dump(&whole).await[INDEX_LOG].to_vec();
    let database = alarms::database(&[row("ns1", "a", 1, None)]).unwrap();
    let mut damaged = database.clone();
    damaged[4096..4200].fill(0xee);
    let file = File {
        snapshot: true,
        session: 3,
        frame: 3,
    };
    let newest = "shop/v1/system/alarms/snapshot/zc/zc";
    let mut corrupt = batch.clone();
    let checksum = corrupt.len() - 6;
    corrupt[checksum] ^= 1;
    let gap = gzip(&frame(3, 6, 0, Change::Pages(5, 1, vec![(1, &page(1))])));
    let unknown = gzip(&frame(3, 3, 0, Change::Write));
    let facet = gzip(&frame(3, 3, 1, Change::New("a/db")));
    for (key, body, reason) in [
        (
            LEADER,
            "{}".into(),
            "alarms/leader.json is no leader record",
        ),
        (
            LEADER,
            record(3, 4).into(),
            "alarms/leader.json is no leader record",
        ),
        (LEADER, record(1 << 33, 1 << 32).into(), "names no session"),
        (INDEX_LOG, corrupt, "log/zc/a3"),
        (INDEX_LOG, batch[..batch.len() / 2].to_vec(), "log/zc/a3"),
        ("shop/v1/system/alarms/log/zc/a7", gap, "missing frames"),
        (
            "shop/v1/system/alarms/log/zc/a4",
            unknown,
            "a frame of a kind",
        ),
        ("shop/v1/system/alarms/log/zc/a4", facet, "other databases"),
        (
            newest,
            log::snapshot(file, &damaged).unwrap(),
            "can't be read",
        ),
        (
            newest,
            log::snapshot(file, &[7; 4096]).unwrap(),
            "can't be read",
        ),
    ] {
        for run in [Run::First, Run::Resumed] {
            let store = Arc::new(whole.fork());
            put(&store, key, body.clone()).await;
            assert_kept(&store, run, reason).await;
        }
    }
    // There was an index, but which session is unknown.
    let store = Arc::new(whole.fork());
    store.delete(&Path::from(LEADER)).await.unwrap();
    assert_kept(&store, Run::First, "leader.json is not").await;
}

#[tokio::test]
async fn an_index_with_nothing_committed_is_empty() {
    // Nobody finished opening one, and a session without a log.
    for leader in [record(1, 0), record(4, 4)] {
        let store = newer().await;
        put(&store, LEADER, leader).await;
        let report = back(&store, Run::First).await.unwrap();
        assert_eq!((report.alarms, report.rows_left_out), (0, 0));
    }
}

/// A cut run's delete may land late, so an entry that is kept must never be
/// the target of one.
#[tokio::test]
async fn an_entry_already_written_is_not_deleted() {
    let store = newer().await;
    let cut = back(&Faulty::new(&store, Fault::Landed, 7), Run::First).await;
    assert!(matches!(cut, Err(Error::Retry(_))), "{cut:?}");
    let kept = dump(&store).await;
    assert!(entries().iter().all(|(key, _)| kept.contains_key(key)));
    let report = back(&store, Run::Resumed).await.unwrap();
    // The four leader.json and the index's four files.
    assert_eq!(report.requests.delete, 8);
}

/// workerd makes the index as it first starts, so an App without one never
/// ran. Entries from before are no alarms of its objects.
#[tokio::test]
async fn an_app_without_an_index_gets_no_entries() {
    let original = newer().await;
    for key in dump(&original).await.keys() {
        if key.starts_with("shop/v1/system/") {
            original.delete(&Path::from(key.as_str())).await.unwrap();
        }
    }
    for first in 1.. {
        let store = Arc::new(original.fork());
        let cut = back(&Faulty::new(&store, Fault::Landed, first), Run::First).await;
        let whole = cut.is_ok();
        if !whole {
            assert_eq!(back(&store, Run::Resumed).await.unwrap().alarms, 0);
        }
        let after = dump(&store).await;
        assert!(!after.keys().any(|key| key.starts_with("shop/v1/alarms/")));
        for id in OBJECTS {
            assert!(after.contains_key(&format!("shop/v1/do/{id}/own.json")));
        }
        if whole {
            assert_eq!(first, 13);
            break;
        }
    }
    let store = Arc::new(InMemory::new());
    let report = back(&store, Run::First).await.unwrap();
    assert_eq!((report.objects, report.alarms), (0, 0));
}

/// The alarms that layout 1's entries in `store` hold, for every object.
async fn old_rows(store: &InMemory) -> Vec<Row> {
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let objects = inspected(store, true).await.unwrap().objects;
    let store = Store::new(store, "shop", &fence, &stop);
    let mut budget = Budget {
        limit: MAX_KEPT,
        used: 0,
    };
    let (listed, _) = list_objects(&store, &mut budget).await.unwrap();
    let (alarms, _) = list_old_alarms(&store, &listed, &mut budget).await.unwrap();
    read_old_alarms(&store, &objects, alarms).await.unwrap()
}

#[tokio::test]
async fn there_and_back_changes_only_the_names_of_alarm_entries() {
    let store = app().await;
    let (before, rows) = (dump(&store).await, old_rows(&store).await);
    assert_eq!(rows, expected_rows());
    let others = |dump: &Dump| -> Dump {
        let mut dump = dump.clone();
        dump.retain(|key, _| !key.starts_with("shop/v1/alarms/"));
        dump
    };
    // The second time with the entries that the first way back wrote, and
    // both with those a clean-up left.
    for clean_up in [false, true, false] {
        run(&store, false).await.unwrap();
        if clean_up {
            let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
            let old = Store::new(&store, "shop", &fence, &stop);
            delete_old_alarms_in(&old, MAX_KEYS).await.unwrap();
        }
        let report = back(&store, Run::First).await.unwrap();
        assert_eq!((report.alarms, report.rows_left_out), (2, 0));
        assert_eq!(others(&dump(&store).await), others(&before));
        assert_eq!(old_rows(&store).await, rows);
    }
}

#[tokio::test]
async fn a_cut_conversion_is_undone_to_the_original_store() {
    let original = app().await;
    let before = dump(&original).await;
    for fault in [Fault::Lost, Fault::Landed] {
        let mut whole = false;
        for first in 1.. {
            let store = Arc::new(original.fork());
            whole |= run(&Faulty::new(&store, fault, first), false).await.is_ok();
            for second in 1.. {
                let store = Arc::new(store.fork());
                let cut = back(&Faulty::new(&store, fault, second), Run::Undo).await;
                let undone = cut.is_ok();
                if let Err(error) = cut {
                    assert!(matches!(error, Error::Retry(_)), "{error:?}");
                    // Either way on from there.
                    let forward = Arc::new(store.fork());
                    assert_eq!(run(&forward, true).await.unwrap().alarms, 2);
                    back(&store, Run::Undo).await.unwrap();
                }
                let after = dump(&store).await;
                assert_eq!(after, before, "{fault:?} at {first}, then {second}");
                if undone {
                    break;
                }
            }
            if whole {
                assert_eq!(first, 9);
                break;
            }
        }
    }
}

#[tokio::test]
async fn only_what_a_conversion_left_is_undone() {
    let store = app().await;
    run(&store, false).await.unwrap();
    let converted = Arc::new(store.fork());
    put(&store, LEADER, record(2, 1)).await;
    assert_kept(&store, Run::Undo, "a newer workerd ran on it").await;
    let store = Arc::new(converted.fork());
    put(&store, "shop/v1/system/alarms/log/ze/a1", "frames").await;
    assert_kept(&store, Run::Undo, "a newer workerd ran on it").await;
    let store = converted;
    put(&store, "shop/v1/do/ns1/new/leader.json", record(1, 1)).await;
    assert_kept(&store, Run::Undo, "has no own.json").await;
}

#[tokio::test]
async fn data_that_changes_after_it_was_read_is_refused() {
    for (key, body) in [
        ("shop/v1/do/ns1/a/leader.json", record(8, 7)),
        ("shop/v1/do/ns1/a/own.json", record(8, 7)),
        ("shop/v1/do/ns2/d/own.json", record(8, 7)),
        (LEADER, record(4, 3)),
    ] {
        let store = newer().await;
        let plan = planned(&store, Run::First).await.unwrap();
        put(&store, key, body.clone()).await;
        let error = returned(&store, plan).await.unwrap_err();
        assert!(matches!(error, Error::Refused(_)), "{key}: {error:?}");
        let after = dump(&store).await;
        assert_eq!(after[key], body);
        assert!(after.contains_key(&key.replace("own.json", "leader.json")));
    }
    // A cut run's delete that lands late is no change: the next run goes on.
    let store = newer().await;
    let cut = back(&Faulty::new(&store, Fault::Lost, 16), Run::First).await;
    assert!(matches!(cut, Err(Error::Retry(_))), "{cut:?}");
    let plan = planned(&store, Run::Resumed).await.unwrap();
    store.delete(&Path::from(LEADER)).await.unwrap();
    let error = returned(&store, plan).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
    assert_eq!(back(&store, Run::Resumed).await.unwrap().alarms, 3);
    // An object that appears fails the check, and the next run takes it.
    let store = newer().await;
    let plan = planned(&store, Run::First).await.unwrap();
    put(&store, "shop/v1/do/ns1/late/leader.json", record(1, 1)).await;
    let error = returned(&store, plan).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
    assert_eq!(back(&store, Run::Resumed).await.unwrap().objects, 5);
}

#[tokio::test]
async fn a_lease_holds_the_way_back_up() {
    let store = newer().await;
    put(
        &store,
        "shop/v1/nodes/n1.json",
        node(lease::now_ms() + 60_000),
    )
    .await;
    let before = dump(&store).await;
    let error = back(&store, Run::First).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
    assert!(error.to_string().contains("nodes/n1.json"), "{error}");
    assert_eq!(dump(&store).await, before);
    put(&store, "shop/v1/nodes/n1.json", "{}").await;
    assert_kept(&store, Run::First, "nodes/n1.json").await;
}

#[tokio::test]
async fn a_stop_and_a_lost_bucket_lease_end_a_way_back_before_its_next_write() {
    let store = newer().await;
    let before = dump(&store).await;
    let (on, off) = (CancellationToken::new(), CancellationToken::new());
    off.cancel();
    for (fence, stop) in [(&on, &off), (&off, &on)] {
        let plan = planned(&store, Run::First).await.unwrap();
        let error = convert_in(
            &Store::new(&store, "shop", &fence.clone().into(), stop),
            plan,
        )
        .await;
        assert!(matches!(error, Err(Error::Retry(_))), "{error:?}");
        assert_eq!(dump(&store).await, before);
    }
}

/// As a conversion to layout 2 can.
#[test]
fn a_way_back_can_be_spawned() {
    use super::super::back::{convert, inspect};
    fn spawnable<T: Send>(_: impl FnOnce(&'static Bucket, &'static CancellationToken) -> T) {}
    spawnable(|bucket, stop| async move {
        let plan = inspect(bucket, "shop", Run::First, stop).await?;
        convert(bucket, "shop", plan, stop).await
    });
}
