use super::super::facets::has_facets;
use super::super::log::{File, Lanes};
use super::back::{Change, batch, frame, gzip, page};
use super::*;
use crate::frames_capnp::snapshot_header;

/// Session 1's snapshot at frame `at` of `lanes`, `None` for a number freed,
/// each with `size` random bytes.
fn snapshot(at: u32, lanes: &[Option<&str>], size: usize) -> (File, Vec<u8>) {
    let file = File {
        snapshot: true,
        session: 1,
        frame: at,
    };
    let mut message = capnp::message::Builder::new_default();
    let mut header = message.init_root::<snapshot_header::Builder>();
    header.set_session(1);
    header.set_frame(at);
    let mut list = header.init_lanes(lanes.len() as u32);
    for (i, lane) in lanes.iter().enumerate() {
        let mut entry = list.reborrow().get(i as u32);
        match lane {
            Some(name) => {
                entry.set_name(name);
                entry.init_sqlite().set_database_size(size as u64);
            }
            None => entry.set_deleted(()),
        }
    }
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).unwrap();
    bytes.extend(random(size * lanes.iter().flatten().count()));
    (file, gzip(&bytes))
}

/// Bytes that gzip can't make smaller.
fn random(size: usize) -> Vec<u8> {
    let mut state = 1u64;
    let next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 56) as u8
    };
    std::iter::repeat_with(next).take(size).collect()
}

fn new(sequence: u32, lane: u32, name: &str) -> Vec<u8> {
    frame(1, sequence, lane, Change::New(name))
}

/// Whether the lanes that session 1's `files` leave have a facet's.
fn facets(files: &[(File, Vec<u8>)]) -> anyhow::Result<bool> {
    facets_of(Lanes::new(1), files)
}

fn facets_of(mut lanes: Lanes, files: &[(File, Vec<u8>)]) -> anyhow::Result<bool> {
    for (file, body) in files {
        lanes.apply(*file, &body[..])?;
    }
    lanes.facets()
}

#[test]
fn a_facet_is_a_live_lane_other_than_the_database() {
    let page = page(1);
    let delete = |sequence, lane| frame(1, sequence, lane, Change::Delete);
    let write = |first, last, lane| frame(1, last, lane, Change::Pages(first, 1, vec![(1, &page)]));
    let both = [new(0, 0, "db"), new(1, 1, "a/db")].concat();
    for (what, files, expected) in [
        ("nothing", vec![], false),
        (
            "its database",
            vec![batch(2, &[new(0, 0, "db"), write(1, 1, 0)])],
            false,
        ),
        (
            "a facet too",
            vec![batch(2, std::slice::from_ref(&both))],
            true,
        ),
        ("a facet alone", vec![batch(1, &[new(0, 0, "a/db")])], true),
        (
            "a facet of a facet",
            vec![batch(1, &[new(0, 0, "a/b%2Fc/db")])],
            true,
        ),
        (
            "a facet deleted",
            vec![batch(3, &[both.clone(), delete(2, 1)])],
            false,
        ),
        (
            "all deleted, and the database anew",
            vec![batch(
                5,
                &[both.clone(), delete(2, 1), delete(3, 0), new(4, 0, "db")],
            )],
            false,
        ),
        (
            "a facet at a freed number",
            vec![batch(4, &[both.clone(), delete(2, 0), new(3, 0, "b/db")])],
            true,
        ),
        (
            "a facet copied from the database",
            vec![batch(
                2,
                &[new(0, 0, "db"), frame(1, 1, 1, Change::Clone("a/db", 0))],
            )],
            true,
        ),
        ("a snapshot", vec![snapshot(7, &[Some("db")], 4096)], false),
        (
            "a snapshot of both",
            vec![snapshot(7, &[Some("db"), Some("a/db")], 4096)],
            true,
        ),
        (
            "a snapshot after one",
            vec![snapshot(7, &[Some("db"), None], 4096)],
            false,
        ),
        (
            "a snapshot, and then a facet",
            vec![
                snapshot(1, &[Some("db")], 4096),
                batch(2, std::slice::from_ref(&both)),
            ],
            true,
        ),
        (
            "a snapshot, and then none",
            vec![
                snapshot(2, &[Some("db"), Some("a/db")], 4096),
                batch(4, &[both.clone(), write(2, 2, 1), delete(3, 1)]),
            ],
            false,
        ),
        // One run of two lanes, merged.
        (
            "pages of both",
            vec![batch(5, &[both.clone(), write(2, 4, 0), write(2, 4, 1)])],
            true,
        ),
    ] {
        assert_eq!(facets(&files).unwrap(), expected, "{what}");
    }
}

#[test]
fn a_frame_larger_than_is_kept_is_passed_over() {
    let pages = vec![page(7); 8192];
    let pages = (1..).zip(pages.iter().map(|page| &page[..])).collect();
    let image = vec![1; 3 << 20];
    let frames = [
        new(0, 0, "db"),
        frame(1, 5, 0, Change::Pages(1, 8192, pages)),
        frame(1, 6, 0, Change::Initialize(&image)),
        new(7, 1, "a/db"),
    ];
    assert!(frames[1].len() > 4 << 20);
    assert!(facets(&[batch(8, &frames)]).unwrap());
    let error = facets(&[batch(
        7,
        &[&frames[1][..frames[1].len() - 8]].map(<[u8]>::to_vec),
    )]);
    assert!(format!("{:#}", error.unwrap_err()).contains("cut short"));
}

#[test]
fn a_log_that_cannot_be_read_is_an_error() {
    let image = page(1);
    let (file, whole) = batch(1, &[new(0, 0, "db")]);
    let mut corrupt = whole.clone();
    let checksum = corrupt.len() - 6;
    corrupt[checksum] ^= 1;
    let gap = frame(1, 6, 0, Change::Pages(5, 1, vec![(1, &image)]));
    let (snapshot_file, _) = snapshot(7, &[Some("db")], 0);
    let header = |lanes: usize| snapshot(7, &vec![Some("a/db"); lanes], 0);
    for (what, files, reason) in [
        ("a checksum", vec![(file, corrupt)], "log/ze/a1"),
        (
            "half a file",
            vec![(file, whole[..whole.len() / 2].to_vec())],
            "log/ze/a1",
        ),
        ("no gzip", vec![(file, b"private".to_vec())], "log/ze/a1"),
        (
            "a gap",
            vec![(file, whole.clone()), batch(7, &[gap])],
            "missing frames before 7",
        ),
        (
            "another session",
            vec![batch(1, &[frame(2, 0, 0, Change::New("db"))])],
            "another session",
        ),
        (
            "another kind",
            vec![batch(1, &[frame(1, 0, 0, Change::NewJournal("db"))])],
            "of a kind",
        ),
        (
            "a write",
            vec![batch(2, &[new(0, 0, "db"), frame(1, 1, 0, Change::Write)])],
            "of a kind",
        ),
        (
            "a dead lane",
            vec![batch(1, &[frame(1, 0, 3, Change::Delete)])],
            "not live",
        ),
        (
            "a far lane",
            vec![batch(1, &[new(0, u32::MAX, "db")])],
            "not free",
        ),
        (
            "too short",
            vec![batch(3, &[new(0, 0, "db")])],
            "shorter than its name",
        ),
        (
            "segments",
            vec![batch(1, &[vec![0xff; 64]])],
            "too many segments",
        ),
        (
            "sizes",
            vec![batch(1, &[[[0; 4], [0xff; 4]].concat()])],
            "cut short",
        ),
        ("a header", vec![header(40_000)], "snapshot/ze/"),
        (
            "no header",
            vec![(snapshot_file, gzip(b"private"))],
            "snapshot/ze/",
        ),
        (
            "its place",
            vec![
                (file, whole.clone()),
                (snapshot_file, snapshot(8, &[], 0).1),
            ],
            "another snapshot's",
        ),
    ] {
        let error = format!("{:#}", facets(&files).expect_err(what));
        assert!(error.contains(reason), "{what}: {error}");
        assert!(!error.contains("private"), "{what}: {error}");
    }
}

#[test]
fn all_files_of_an_object_unpack_within_one_limit() {
    let page = page(1);
    let write = |at| frame(1, at, 0, Change::Pages(at, 1, vec![(1, &page)]));
    let first = [new(0, 0, "db"), write(1)];
    // Frames that were applied before are passed over, however many.
    let mut second = vec![write(1); 500];
    second.push(write(2));
    let size: usize = first.iter().chain(&second).map(Vec::len).sum();
    let files = [batch(2, &first), batch(3, &second)];
    let within = |limit: usize| facets_of(Lanes::within(1, limit as u64), &files);
    assert!(!within(size).unwrap());
    for limit in [size - 1, size / 2, 0] {
        let error = format!("{:#}", within(limit).unwrap_err());
        assert!(error.contains("unpacks to too much"), "{error}");
    }
}

#[test]
fn an_object_has_only_so_many_lanes() {
    let lanes = |count: u32| {
        let frames: Vec<_> = (0..count).map(|at| new(at, at, "a/db")).collect();
        facets(&[batch(count, &frames)])
    };
    assert!(lanes(1 << 16).unwrap());
    let error = format!("{:#}", lanes((1 << 16) + 1).unwrap_err());
    assert!(error.contains("too many lanes"), "{error}");
}

const OBJECT: &str = "shop/v1/do/ns1/a";
const OBJECT_LEADER: &str = "shop/v1/do/ns1/a/leader.json";
const FIRST_LOG: &str = "shop/v1/do/ns1/a/log/ze/a1";
const SECOND_LOG: &str = "shop/v1/do/ns1/a/log/zd/a1";

fn log_of(session: u32, name: &str) -> Vec<u8> {
    gzip(&frame(session, 0, 0, Change::New(name)))
}

#[tokio::test]
async fn an_objects_facets_are_those_of_the_session_its_record_names() {
    let store = InMemory::new();
    assert!(!has_facets(&store, OBJECT).await.unwrap());
    put(&store, FIRST_LOG, log_of(1, "a/db")).await;
    put(&store, SECOND_LOG, log_of(2, "db")).await;
    // Of another object.
    put(&store, "shop/v1/do/ns1/ab/log/ze/a1", log_of(1, "a/db")).await;
    assert!(!has_facets(&store, OBJECT).await.unwrap());
    for (from, expected) in [(0, false), (1, true), (2, false), (3, false)] {
        put(&store, OBJECT_LEADER, record(3, from)).await;
        assert_eq!(
            has_facets(&store, OBJECT).await.unwrap(),
            expected,
            "{from}"
        );
    }
    let long = format!("{}{}", record(3, 2), " ".repeat(5000));
    for body in ["private", &record(3, 4), &record(1 << 33, 1 << 32), &long] {
        put(&store, OBJECT_LEADER, body.to_owned()).await;
        let error = format!("{:#}", has_facets(&store, OBJECT).await.unwrap_err());
        assert!(error.starts_with("leader.json is"), "{error}");
    }
}

#[tokio::test]
async fn a_large_snapshot_is_read_only_as_far_as_its_header() {
    let store = InMemory::new();
    put(&store, OBJECT_LEADER, record(1, 1)).await;
    for (name, expected) in [("db", false), ("a/db", true)] {
        let (file, body) = snapshot(7, &[Some(name)], 4 << 20);
        // What follows the header isn't looked at, damaged as it is.
        let half = body[..body.len() / 2].to_vec();
        put(&store, &format!("{OBJECT}/{}", file.key()), half).await;
        assert_eq!(has_facets(&store, OBJECT).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn an_object_taken_over_meanwhile_is_read_again() {
    for (key, kept) in [(FIRST_LOG, None), (FIRST_LOG, Some(log_of(1, "db")))] {
        let store = Arc::new(InMemory::new());
        put(&store, OBJECT_LEADER, record(1, 1)).await;
        put(&store, FIRST_LOG, log_of(1, "db")).await;
        let changes = vec![
            (SECOND_LOG, Some(log_of(2, "a/db"))),
            (OBJECT_LEADER, Some(record(2, 2).into_bytes())),
            (FIRST_LOG, kept),
        ];
        let store = Faulty {
            takeover: Arc::new(Mutex::new(Some((key, changes)))),
            ..Faulty::sound(&store)
        };
        assert!(has_facets(&store, OBJECT).await.unwrap());
    }
}
