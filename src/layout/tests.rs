use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::TryStreamExt as _;
use futures::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

use super::*;

mod back;
mod facets;

const NO_WAIT: Wait = Wait {
    limit: Duration::ZERO,
    interval: Duration::ZERO,
};

const SNAPSHOT: &str = "shop/v1/system/alarms/snapshot/ze/zf";
const LEADER: &str = "shop/v1/system/alarms/leader.json";

/// What a write does once a [`Faulty`] store's turn comes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// It and every write after it fails, and none lands.
    Lost,
    /// It lands and fails; every write after it fails and doesn't land.
    Landed,
    /// Every conditional write from then on lands, and answers what a store
    /// client's second try of it gets.
    Repeated,
    /// It alone is answered as if it had landed, but doesn't.
    Dropped,
}

/// A store whose writes go wrong from the `from`-th on, counted from 1.
#[derive(Clone, Debug)]
struct Faulty {
    inner: Arc<InMemory>,
    fault: Fault,
    from: usize,
    writes: Arc<AtomicUsize>,
    /// A key that is listed one byte smaller than it is.
    understated: Option<&'static str>,
    /// What another Instance writes, or deletes, just before a key is read.
    takeover: Arc<Mutex<Option<Takeover>>>,
}

type Takeover = (&'static str, Vec<(&'static str, Option<Vec<u8>>)>);

fn broken() -> object_store::Error {
    object_store::Error::Generic {
        store: "test",
        source: "cut".into(),
    }
}

impl Faulty {
    fn new(inner: &Arc<InMemory>, fault: Fault, from: usize) -> Self {
        Self {
            inner: inner.clone(),
            fault,
            from,
            writes: Arc::default(),
            understated: None,
            takeover: Arc::default(),
        }
    }

    fn sound(inner: &Arc<InMemory>) -> Self {
        Self::new(inner, Fault::Lost, usize::MAX)
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Whether the next write lands, and whether it fails.
    fn write(&self) -> (bool, bool) {
        let nth = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fault {
            _ if nth < self.from => (true, false),
            Fault::Lost => (false, true),
            Fault::Landed => (nth == self.from, true),
            Fault::Repeated => (true, false),
            Fault::Dropped => (nth != self.from, false),
        }
    }
}

impl fmt::Display for Faulty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Faulty({:?} from {})", self.fault, self.from)
    }
}

#[async_trait]
impl ObjectStore for Faulty {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        let (lands, fails) = self.write();
        let mode = opts.mode.clone();
        let written = match lands {
            true => self.inner.put_opts(location, payload, opts).await?,
            false if fails => return Err(broken()),
            false => PutResult {
                e_tag: None,
                version: None,
                extensions: Default::default(),
            },
        };
        let path = location.to_string();
        let source = "it is there already".into();
        match mode {
            _ if fails => Err(broken()),
            PutMode::Create if self.fault == Fault::Repeated => {
                Err(object_store::Error::AlreadyExists { path, source })
            }
            PutMode::Update(_) if self.fault == Fault::Repeated => {
                Err(object_store::Error::Precondition { path, source })
            }
            _ => Ok(written),
        }
    }

    async fn put_multipart_opts(
        &self,
        _: &Path,
        _: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        panic!("a conversion makes no multipart upload")
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        let takeover =
            (self.takeover.lock().unwrap()).take_if(|(key, _)| *key == location.as_ref());
        for (key, body) in takeover.into_iter().flat_map(|(_, changes)| changes) {
            match body {
                Some(body) => put(&self.inner, key, body).await,
                None => self.inner.delete(&Path::from(key)).await?,
            }
        }
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let store = self.clone();
        let deleted = locations.then(move |location| {
            let store = store.clone();
            async move {
                let location = location?;
                let (lands, fails) = store.write();
                if lands {
                    store.inner.delete(&location).await?;
                }
                match fails {
                    true => Err(broken()),
                    false => Ok(location),
                }
            }
        });
        deleted.boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let understated = self.understated;
        let listed = self.inner.list(prefix).map_ok(move |mut object| {
            if Some(object.location.as_ref()) == understated {
                object.size -= 1;
            }
            object
        });
        listed.boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, _: &Path, _: &Path, _: CopyOptions) -> object_store::Result<()> {
        panic!("a conversion copies nothing")
    }
}

fn record(epoch: u64, from: u64) -> String {
    format!(r#"{{"node":"n1","epoch":{epoch},"from":{from}}}"#)
}

fn node(expires_ms: u64) -> String {
    format!(r#"{{"node":"n1","address":"127.0.0.1:1","expires_ms":{expires_ms}}}"#)
}

async fn put(store: &InMemory, key: &str, body: impl Into<PutPayload>) {
    store.put(&Path::from(key), body.into()).await.unwrap();
}

/// An App in layout 1 with every kind of thing a conversion meets, beside
/// another App.
async fn app() -> Arc<InMemory> {
    let store = Arc::new(InMemory::new());
    let entry = |node: &str, due, id: &str, seq| {
        let (due, seq) = (log::ascending(due), log::ascending(seq));
        format!("shop/v1/alarms/{node}/{due}/{id}/{seq}")
    };
    for (key, body) in [
        ("shop/v1/nodes/n1.json", node(0)),
        // Several alarm entries, the later one with the name.
        ("shop/v1/do/ns1/a/own.json", record(3, 3)),
        ("shop/v1/do/ns1/a/log/zc/a4", "frames of a".into()),
        // No alarm, and a record in another spelling.
        (
            "shop/v1/do/ns1/b/own.json",
            r#"{"from": 1, "epoch": 1, "node": ""}"#.into(),
        ),
        // An alarm without a name, and a leader that died while it opened.
        ("shop/v1/do/ns2/c/own.json", record(5, 4)),
        ("shop/v1/do/ns2/c/snapshot/zb/zf", "snapshot of c".into()),
        // No record: absent in either layout, though an alarm names it.
        ("shop/v1/do/ns2/ghost/log/ze/a1", "frames of ghost".into()),
        ("shop/r2/photos/own.json", "a stored file".into()),
        ("shop-2/v1/do/ns1/a/own.json", record(9, 9)),
        ("shop-2/v1/alarms/n1/a1/ns1/a/a1", "".into()),
    ] {
        put(&store, key, body).await;
    }
    put(&store, &entry("n1", 9_000, "ns1/a", 1), "Zoë").await;
    put(&store, &entry("n2", 300, "ns1/a", 7), "").await;
    put(&store, &entry("n2", 4_000, "ns1/a", 8), "").await;
    put(&store, &entry("n1", 1_767_225_600_000, "ns2/c", 2), "").await;
    put(&store, &entry("n1", 5, "ns2/ghost", 3), "ghost").await;
    store
}

fn expected_rows() -> Vec<Row> {
    let row = |namespace: &str, actor: &str, due_ms, name: Option<&str>, epoch| Row {
        id: (namespace.into(), actor.into()),
        due_ms,
        name: name.map(|name| name.as_bytes().to_vec()),
        epoch,
    };
    vec![
        row("ns1", "a", 300, Some("Zoë"), 3),
        row("ns2", "c", 1_767_225_600_000, None, 5),
    ]
}

type Dump = BTreeMap<String, Bytes>;

async fn dump(store: &InMemory) -> Dump {
    let listed: Vec<_> = store.list(None).try_collect().await.unwrap();
    let mut dump = Dump::new();
    for object in listed {
        let body = store.get(&object.location).await.unwrap().bytes().await;
        dump.insert(object.location.to_string(), body.unwrap());
    }
    dump
}

fn index_rows(dump: &Dump) -> Vec<Row> {
    let replay = log::Replay::snapshot(&dump[SNAPSHOT]).unwrap();
    assert_eq!(replay.next, (1, 0));
    alarms::rows(replay.database().unwrap()).unwrap()
}

/// `dump` with the index's rows for its bytes.
fn comparable(mut dump: Dump) -> Dump {
    let rows = format!("{:?}", index_rows(&dump));
    dump.insert(SNAPSHOT.into(), rows.into());
    dump
}

async fn inspected(store: &dyn ObjectStore, marked: bool) -> Result<Plan> {
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let store = Store::new(store, "shop", &fence, &stop);
    inspect_in(&store, marked, &NO_WAIT, MAX_KEPT).await
}

async fn converted(store: &dyn ObjectStore, plan: Plan) -> Result<Report> {
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    convert_in(&Store::new(store, "shop", &fence, &stop), plan).await
}

async fn run(store: &dyn ObjectStore, marked: bool) -> Result<Report> {
    let plan = inspected(store, marked).await?;
    converted(store, plan).await
}

/// Asserts that `store` is refused for good for `reason`, and left as it was.
async fn assert_refused(store: &Arc<InMemory>, marked: bool, reason: &str) {
    let before = dump(store).await;
    let faulty = Faulty::sound(store);
    let error = run(&faulty, marked).await.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(faulty.writes(), 0);
    assert_eq!(dump(store).await, before);
}

#[tokio::test]
async fn an_app_is_converted_and_the_rest_of_the_bucket_left_alone() {
    let store = app().await;
    let mut expected = dump(&store).await;
    let faulty = Faulty::sound(&store);
    let report = run(&faulty, false).await.unwrap();

    for id in ["ns1/a", "ns1/b", "ns2/c"] {
        let record = expected.insert(
            format!("shop/v1/do/{id}/own.json"),
            Bytes::from_static(RETIRED),
        );
        expected.insert(format!("shop/v1/do/{id}/leader.json"), record.unwrap());
    }
    expected.insert(LEADER.into(), Bytes::from_static(INDEX_RECORD));
    let mut after = dump(&store).await;
    assert_eq!(index_rows(&after), expected_rows());
    after.remove(SNAPSHOT);
    assert_eq!(after, expected);
    let (objects, alarms) = (report.objects, report.alarms);
    assert_eq!((objects, alarms, report.without_record), (3, 2, 1));
    assert_eq!(report.entries_left_out, 1);
    assert_eq!(report.requests.put, 8);
    assert_eq!(report.requests.put, faulty.writes());
    // nodes/, do/ twice, alarms/ and system/alarms/.
    assert_eq!(report.requests.list, 5);
    // The node, 3 records, 1 name, the index and its leader.json.
    assert_eq!(report.requests.get, 7);
    assert_eq!(report.requests.delete, 0);
}

#[tokio::test]
async fn an_app_without_alarms_gets_an_empty_index() {
    let store = Arc::new(InMemory::new());
    put(&store, "shop/v1/do/ns1/a/own.json", record(1, 1)).await;
    let report = run(&store, false).await.unwrap();
    assert_eq!((report.objects, report.alarms), (1, 0));
    assert_eq!(index_rows(&dump(&store).await), []);
}

#[tokio::test]
async fn an_app_that_stored_nothing_is_converted() {
    let store = Arc::new(InMemory::new());
    let report = run(&store, false).await.unwrap();
    assert_eq!((report.objects, report.alarms), (0, 0));
    let after = dump(&store).await;
    assert_eq!(after.keys().collect::<Vec<_>>(), [LEADER, SNAPSHOT]);
}

/// Cuts a run at each of its writes, and the run that follows at each of
/// its own, then lets a third finish.
#[tokio::test]
async fn a_run_cut_after_any_write_is_finished_by_the_next() {
    let original = app().await;
    let records = dump(&original).await;
    let uncut = Arc::new(original.fork());
    run(&uncut, false).await.unwrap();
    let uncut = comparable(dump(&uncut).await);

    let no_record_is_lost = |dump: &Dump| {
        for id in ["ns1/a", "ns1/b", "ns2/c"] {
            let own = format!("shop/v1/do/{id}/own.json");
            let leader = format!("shop/v1/do/{id}/leader.json");
            let record = Some(&records[&own]);
            assert!(dump.get(&own) == record || dump.get(&leader) == record);
        }
    };
    for fault in [Fault::Lost, Fault::Landed] {
        let mut cuts = 0;
        for first in 1.. {
            let store = Arc::new(original.fork());
            let cut = run(&Faulty::new(&store, fault, first), false).await;
            if cut.is_ok() {
                break;
            }
            cuts += 1;
            assert!(matches!(cut, Err(Error::Retry(_))), "{cut:?}");
            no_record_is_lost(&dump(&store).await);
            for second in 1.. {
                let store = Arc::new(store.fork());
                let cut = run(&Faulty::new(&store, fault, second), true).await;
                no_record_is_lost(&dump(&store).await);
                let whole = cut.is_ok();
                let report = match cut {
                    Ok(report) => report,
                    Err(error) => {
                        assert!(matches!(error, Error::Retry(_)), "{error:?}");
                        run(&store, true).await.unwrap()
                    }
                };
                assert_eq!(report.requests.delete, 0);
                assert_eq!((report.objects, report.alarms), (3, 2));
                let after = comparable(dump(&store).await);
                assert_eq!(after, uncut, "{fault:?} at {first}, then {second}");
                if whole {
                    break;
                }
            }
        }
        assert_eq!(cuts, 8, "a write for each of the uncut run's");
    }
}

#[tokio::test]
async fn a_write_whose_answer_was_lost_and_that_was_sent_again_counts() {
    let store = app().await;
    let uncut = Arc::new(store.fork());
    run(&uncut, false).await.unwrap();
    run(&Faulty::new(&store, Fault::Repeated, 1), false)
        .await
        .unwrap();
    let after = comparable(dump(&store).await);
    assert_eq!(after, comparable(dump(&uncut).await));
}

#[tokio::test]
async fn a_write_that_the_store_only_claims_to_have_made_fails_the_check() {
    let original = app().await;
    for from in 1..=8 {
        let store = Arc::new(original.fork());
        let error = run(&Faulty::new(&store, Fault::Dropped, from), false).await;
        assert!(matches!(error, Err(Error::Retry(_))), "{from}: {error:?}");
    }
}

#[tokio::test]
async fn data_a_newer_workerd_wrote_is_refused() {
    for key in [
        "shop/v1/do/ns1/a/leader.json",
        "shop/v1/do/ns9/new/leader.json",
        LEADER,
        SNAPSHOT,
        "shop/v1/system/alarms/log/ze/a0",
    ] {
        let store = app().await;
        // The same bytes as own.json: still not a conversion's.
        put(&store, key, record(3, 3)).await;
        assert_refused(&store, false, "newer workerd").await;
    }
}

#[tokio::test]
async fn an_alarm_index_a_newer_workerd_took_over_is_refused() {
    for (key, body) in [
        ("shop/v1/system/alarms/log/ze/a0", "frames".into()),
        ("shop/v1/system/alarms/snapshot/zd/zf", "snapshot".into()),
        (LEADER, record(2, 1)),
    ] {
        // Beside a whole index of a run cut short, and alone.
        for cut in [true, false] {
            let store = app().await;
            if cut {
                run(&store, false).await.unwrap();
            }
            put(&store, key, body.clone()).await;
            assert_refused(&store, true, "newer workerd").await;
        }
    }
}

/// The index a cut run left is written over, so that no delete the store
/// carries out late can remove a later run's.
#[tokio::test]
async fn an_index_a_cut_run_left_is_replaced_in_place() {
    for leader in [true, false] {
        let store = app().await;
        put(&store, SNAPSHOT, "of a cut run").await;
        if leader {
            put(&store, LEADER, INDEX_RECORD).await;
        }
        let report = run(&store, true).await.unwrap();
        assert_eq!(report.requests.delete, 0);
        assert_eq!(index_rows(&dump(&store).await), expected_rows());
    }
}

#[tokio::test]
async fn a_record_that_is_none_is_refused() {
    for body in [
        "",
        "{}",
        "not json",
        r#"{"node":"n1","epoch":1}"#,
        r#"{"node":"n1","epoch":"1","from":1}"#,
        r#"{"retired":"by someone else"}"#,
    ] {
        for marked in [false, true] {
            let store = app().await;
            put(&store, "shop/v1/do/ns1/b/own.json", body).await;
            assert_refused(&store, marked, "do/ns1/b/own.json").await;
        }
    }
}

#[tokio::test]
async fn a_cut_conversion_whose_records_do_not_match_is_refused() {
    let own = "shop/v1/do/ns1/b/own.json";
    let leader = "shop/v1/do/ns1/b/leader.json";
    // leader.json is not what own.json says.
    let store = app().await;
    put(&store, leader, record(2, 2)).await;
    assert_refused(&store, true, "do/ns1/b/leader.json").await;
    // own.json is retired, and leader.json missing or no record.
    let store = app().await;
    put(&store, own, RETIRED).await;
    assert_refused(&store, true, "do/ns1/b/").await;
    assert_refused(&store, false, "do/ns1/b/").await;
    put(&store, leader, "{}").await;
    assert_refused(&store, true, "do/ns1/b/leader.json").await;
    // leader.json alone.
    let store = app().await;
    put(&store, "shop/v1/do/ns1/new/leader.json", record(1, 1)).await;
    assert_refused(&store, true, "do/ns1/new/").await;
}

#[tokio::test]
async fn a_record_that_changes_after_it_was_read_is_refused() {
    let store = app().await;
    let plan = inspected(&store, false).await.unwrap();
    let own = "shop/v1/do/ns1/a/own.json";
    put(&store, own, record(4, 3)).await;
    let error = converted(&store, plan).await.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    let after = dump(&store).await;
    assert_eq!(after[own], record(4, 3));
    // Nor does another run take the older record for the object's.
    assert_refused(&store, true, "do/ns1/a/leader.json").await;
}

#[tokio::test]
async fn a_leader_record_that_appears_after_the_listing_is_refused() {
    let store = app().await;
    let plan = inspected(&store, false).await.unwrap();
    let leader = "shop/v1/do/ns1/a/leader.json";
    put(&store, leader, record(4, 4)).await;
    let error = converted(&store, plan).await.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    let after = dump(&store).await;
    assert_eq!(after[leader], record(4, 4));
    assert_eq!(after["shop/v1/do/ns1/a/own.json"], record(3, 3));
}

#[tokio::test]
async fn an_object_that_appears_during_the_run_fails_the_check() {
    let store = app().await;
    let plan = inspected(&store, false).await.unwrap();
    put(&store, "shop/v1/do/ns1/late/own.json", record(1, 1)).await;
    let error = converted(&store, plan).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
    // The next run takes it along.
    assert_eq!(run(&store, true).await.unwrap().objects, 4);
}

#[tokio::test]
async fn a_live_lease_is_waited_for_and_then_named() {
    let store = app().await;
    let nodes = "shop/v1/nodes/n1.json";
    // Past its end, but not by the clocks' skew.
    put(&store, nodes, node(lease::now_ms() - 1_000)).await;
    let before = dump(&store).await;
    let error = run(&store, false).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
    assert!(error.to_string().contains("n1"), "{error}");
    assert_eq!(dump(&store).await, before);

    put(&store, nodes, node(lease::now_ms() - CLOCK_SKEW_MS + 300)).await;
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let wait = Wait {
        limit: Duration::from_secs(20),
        interval: Duration::from_millis(50),
    };
    let waited = Store::new(&store, "shop", &fence, &stop);
    inspect_in(&waited, false, &wait, MAX_KEPT).await.unwrap();
    assert!(waited.requests().list > 2);
}

#[tokio::test]
async fn an_unreadable_lease_is_refused() {
    let store = app().await;
    put(&store, "shop/v1/nodes/n2.json", "{}").await;
    assert_refused(&store, false, "nodes/n2.json").await;
}

/// An App's own Instance can write its Prefix, so nothing read from it may
/// take organismd's memory.
#[tokio::test]
async fn an_oversized_object_is_refused_before_any_write() {
    let padded = |body: String| body + &" ".repeat(4 << 10);
    let entry = format!("alarms/n1/{}/ns2/c/a9", log::ascending(1));
    for (key, body) in [
        ("do/ns1/b/own.json", padded(record(1, 1))),
        ("nodes/n1.json", padded(node(0))),
        (entry.as_str(), "n".repeat((64 << 10) + 1)),
    ] {
        let store = app().await;
        put(&store, &format!("shop/v1/{key}"), body).await;
        for marked in [false, true] {
            assert_refused(&store, marked, key).await;
        }
    }
    let store = app().await;
    put(&store, "shop/v1/do/ns1/b/own.json", RETIRED).await;
    let leader = "do/ns1/b/leader.json";
    put(&store, &format!("shop/v1/{leader}"), padded(record(1, 1))).await;
    assert_refused(&store, true, leader).await;
}

#[tokio::test]
async fn a_name_larger_than_any_record_is_kept() {
    let store = app().await;
    let entry = format!("shop/v1/alarms/n1/{}/ns2/c/a9", log::ascending(1));
    put(&store, &entry, "n".repeat(64 << 10)).await;
    assert_eq!(run(&store, false).await.unwrap().alarms, 2);
}

/// Twenty objects, their records and their alarms' names padded to the given
/// sizes, and what a conversion of them counts against its budget.
async fn padded_app(record_size: usize, name_size: usize) -> (Arc<InMemory>, u64) {
    let store = Arc::new(InMemory::new());
    let mut counted = 0;
    for nth in 0..20 {
        let own = format!("do/ns1/{nth:02}/own.json");
        let body = format!("{:record_size$}", record(1, 1));
        counted += (own.len() + body.len()) as u64 + OVERHEAD;
        put(&store, &format!("shop/v1/{own}"), body).await;
        let entry = format!("alarms/n1/a5/ns1/{nth:02}/a1");
        counted += entry.len() as u64 + name_size as u64 * NAME_COPIES + OVERHEAD;
        put(&store, &format!("shop/v1/{entry}"), "n".repeat(name_size)).await;
    }
    (store, counted)
}

/// Asserts that a conversion may not keep `store`, and reads none of it.
async fn assert_over_budget(store: &Arc<InMemory>, budget: u64) {
    let before = dump(store).await;
    let faulty = Faulty::sound(store);
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let inspecting = Store::new(&faulty, "shop", &fence, &stop);
    let error = inspect_in(&inspecting, false, &NO_WAIT, budget).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::Refused(_)), "{error:?}");
    assert!(error.to_string().contains(&budget.to_string()), "{error}");
    assert_eq!(inspecting.requests().get, 0);
    assert_eq!(faulty.writes(), 0);
    assert_eq!(dump(store).await, before);
}

#[tokio::test]
async fn records_and_names_over_the_budget_are_refused_unread() {
    let (records, _) = padded_app(1_000, 0).await;
    assert_over_budget(&records, 10_000).await;
    let (names, _) = padded_app(40, 1_000).await;
    assert_over_budget(&names, 10_000).await;
}

#[tokio::test]
async fn an_app_at_the_budget_is_converted_and_a_cut_run_counts_the_same() {
    let (store, counted) = padded_app(40, 100).await;
    assert_over_budget(&store, counted - 1).await;
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    for marked in [false, true] {
        let inspecting = Store::new(&store, "shop", &fence, &stop);
        let plan = inspect_in(&inspecting, marked, &NO_WAIT, counted).await;
        converted(&store, plan.unwrap()).await.unwrap();
    }
}

#[tokio::test]
async fn an_object_larger_than_it_was_listed_is_read_again_later() {
    let entry = format!("shop/v1/alarms/n1/{}/ns1/a/a1", log::ascending(9_000));
    let entry: &str = entry.leak();
    for key in ["shop/v1/do/ns1/a/own.json", entry] {
        let store = app().await;
        let before = dump(&store).await;
        let mut faulty = Faulty::sound(&store);
        faulty.understated = Some(key);
        let error = run(&faulty, false).await.unwrap_err();
        assert!(matches!(error, Error::Retry(_)), "{key}: {error:?}");
        assert_eq!(dump(&store).await, before);
    }
}

#[tokio::test]
async fn a_live_lease_is_named_by_its_key_and_not_by_what_it_holds() {
    let store = app().await;
    let lease = node(lease::now_ms() + 60_000).replace("n1", "text-of-the-app");
    put(&store, "shop/v1/nodes/n1.json", lease).await;
    let error = run(&store, false).await.unwrap_err().to_string();
    assert!(!error.contains("text-of-the-app"), "{error:?}");
    let expected = "an Instance may still run: nodes/n1.json is a lease that has not ended";
    assert!(error.contains(expected), "{error}");
}

#[tokio::test]
async fn a_control_character_in_a_key_is_not_passed_on() {
    let store = app().await;
    let key = format!("shop/v1/do/ns1/{}31m/leader.json", char::from(0x9b_u8));
    // As S3 lists it: `put` would encode the character.
    let path = Path::parse(&key).unwrap();
    store.put(&path, record(1, 1).into()).await.unwrap();
    // The supervisor takes the reason itself.
    let Err(Error::Refused(reason)) = run(&store, true).await else {
        panic!("not refused");
    };
    assert!(reason.contains("has no own.json beside it"), "{reason:?}");
    assert!(!reason.contains(char::is_control), "{reason:?}");
}

#[tokio::test]
async fn an_old_alarm_entry_is_deleted_under_the_key_it_was_listed_with() {
    let store = Arc::new(InMemory::new());
    let entry = async |key: String| {
        let path = Path::parse(key).unwrap();
        store.put(&path, "x".into()).await.unwrap();
    };
    for odd in ["a%b", "a#b", "a~b", "%2525"] {
        entry(format!("shop/v1/alarms/{odd}")).await;
    }
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let old = Store::new(&store, "shop", &fence, &stop);
    assert_eq!(delete_old_alarms_in(&old, 2).await.unwrap(), 4);
    assert!(dump(&store).await.is_empty());

    // One entry a pass: more than it goes on for.
    for nth in 0..=MAX_PASSES {
        entry(format!("shop/v1/alarms/{nth:04}")).await;
    }
    let error = delete_old_alarms_in(&old, 1).await.unwrap_err();
    assert!(matches!(error, Error::Retry(_)), "{error:?}");
}

#[tokio::test]
async fn an_index_larger_than_any_record_is_read_back() {
    let store = Arc::new(InMemory::new());
    let mut noise = 1_u64;
    for _ in 0..3_000 {
        let id: String = (0..4)
            .map(|_| {
                noise = noise
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                format!("{:016x}", noise ^ (noise >> 29))
            })
            .collect();
        put(
            &store,
            &format!("shop/v1/do/ns1/{id}/own.json"),
            record(1, 1),
        )
        .await;
        put(&store, &format!("shop/v1/alarms/n1/a5/ns1/{id}/a1"), "").await;
    }
    assert_eq!(run(&store, false).await.unwrap().alarms, 3_000);
    assert!(dump(&store).await[SNAPSHOT].len() > 64 << 10);
}

#[tokio::test]
async fn a_stop_and_a_lost_bucket_lease_end_a_run_before_its_next_write() {
    let store = app().await;
    let before = dump(&store).await;
    let (on, off) = (CancellationToken::new(), CancellationToken::new());
    off.cancel();
    for (fence, stop) in [(&on, &off), (&off, &on)] {
        let plan = inspected(&store, false).await.unwrap();
        let error = convert_in(
            &Store::new(&store, "shop", &fence.clone().into(), stop),
            plan,
        )
        .await;
        assert!(matches!(error, Err(Error::Retry(_))), "{error:?}");
        assert_eq!(dump(&store).await, before);
    }
    let fence = on.clone().into();
    let stopped = Store::new(&store, "shop", &fence, &off);
    let error = inspect_in(&stopped, false, &NO_WAIT, MAX_KEPT).await;
    assert!(matches!(error, Err(Error::Retry(_))), "{error:?}");
}

#[tokio::test]
async fn deleting_the_old_index_deletes_nothing_else() {
    let store = app().await;
    run(&store, false).await.unwrap();
    let mut expected = dump(&store).await;
    expected.retain(|key, _| !key.starts_with("shop/v1/alarms/"));
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    let old = Store::new(&store, "shop", &fence, &stop);
    // Five entries, two at a time.
    assert_eq!(delete_old_alarms_in(&old, 2).await.unwrap(), 5);
    assert_eq!(dump(&store).await, expected);
    assert_eq!(delete_old_alarms_in(&old, 2).await.unwrap(), 0);
}

#[test]
fn names_sort_as_their_numbers() {
    let values = [0, 1, 0xf, 0x10, 0xff, 0x100, 0xffff_ffff, u64::MAX];
    let up: Vec<_> = values.iter().map(|&value| log::ascending(value)).collect();
    let down: Vec<_> = values.iter().map(|&value| log::descending(value)).collect();
    assert_eq!(up[..4], ["a0", "a1", "af", "b10"]);
    assert_eq!(down[..4], ["zf", "ze", "z0", "yef"]);
    assert!(up.is_sorted());
    assert!(down.iter().rev().is_sorted());
    for (value, (up, down)) in values.iter().zip(up.iter().zip(&down)) {
        assert_eq!(log::parse(up, true), Some(*value));
        assert_eq!(log::parse(down, false), Some(*value));
    }
    for name in ["", "b1", "a", "aG", "aA", "~1", "\u{e9}1"] {
        assert_eq!(log::parse(name, true), None, "{name}");
        assert_eq!(log::parse(name, false), None, "{name}");
    }
    let file = |snapshot| log::File {
        snapshot,
        session: 1,
        frame: 0x10,
    };
    assert_eq!(file(true).key(), "snapshot/ze/yef");
    assert_eq!(file(false).key(), "log/ze/b10");
}

#[test]
fn an_entrys_key_is_read_as_workerd_wrote_it() {
    let id = ("ns".to_string(), "actor".to_string());
    for key in ["alarms/n1/b10/ns/actor/a1", "alarms/n1/b10/ns/actor"] {
        assert_eq!(alarms::parse_entry(key), Some((id.clone(), 16)), "{key}");
    }
    for key in [
        "alarms/n1/b10/ns",
        "alarms/n1/10/ns/actor/a1",
        "alarms/n1/b10/ns/actor/1",
        "alarms/n1/b10/ns/actor/a1/more",
        "do/n1/b10/ns/actor/a1",
    ] {
        assert_eq!(alarms::parse_entry(key), None, "{key}");
    }
}

#[test]
fn the_index_is_the_snapshot_workerd_would_write() {
    use crate::frames_capnp::{SnapshotJustification, snapshot_header};
    use std::io::Read as _;

    let database = alarms::database(&expected_rows()).unwrap();
    // The page size, and that the database is in WAL mode, as workerd's.
    assert_eq!(database[16..20], [0x10, 0, 2, 2]);
    let snapshot = log::snapshot(INDEX_SNAPSHOT, &database).unwrap();

    let mut plain = Vec::new();
    let mut decoder = flate2::read::GzDecoder::new(&snapshot[..]);
    decoder.read_to_end(&mut plain).unwrap();
    let mut rest = &plain[..];
    let message = capnp::serialize::read_message(&mut rest, Default::default()).unwrap();
    assert_eq!(rest, database);
    let header = message.get_root::<snapshot_header::Reader>().unwrap();
    assert_eq!((header.get_session(), header.get_frame()), (1, 0));
    assert_eq!(
        header.get_justification().unwrap(),
        SnapshotJustification::ColdStartMitigation
    );
    assert_eq!(header.get_lanes().unwrap().len(), 1);
    let lane = header.get_lanes().unwrap().get(0);
    assert_eq!(lane.get_name().unwrap(), "db");
    let Ok(snapshot_header::lane::Sqlite(sqlite)) = lane.which() else {
        panic!("not a database");
    };
    assert_eq!(sqlite.get_database_size(), database.len() as u64);

    // A cut or a damaged snapshot is no empty index.
    assert!(log::Replay::snapshot(&snapshot[..snapshot.len() - 9]).is_err());
    let mut damaged = snapshot.clone();
    let checksum = damaged.len() - 6;
    damaged[checksum] ^= 1;
    assert!(log::Replay::snapshot(&damaged).is_err());
}

#[test]
fn the_index_holds_the_schema_and_workerds_defaults() {
    let database = alarms::database(&expected_rows()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alarms.sqlite");
    std::fs::write(&path, database).unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    let texts = |sql: &str| -> Vec<String> {
        let mut select = connection.prepare(sql).unwrap();
        let rows = select.query_map((), |row| row.get(0)).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let written =
        texts("SELECT sql || ';' FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid");
    let schema = alarms::SCHEMA.map(|sql| sql.replace("IF NOT EXISTS ", ""));
    assert_eq!(written, schema);
    assert_eq!(texts("PRAGMA integrity_check"), ["ok"]);
    let others = texts(
        "SELECT typeof(name) || ' ' || seq || ' ' || typeof(owner_node)
         FROM cluster_alarms ORDER BY namespace",
    );
    assert_eq!(others, ["blob 0 null", "null 0 null"]);
}

/// A conversion runs in a task of the Supervisor's.
#[test]
fn a_conversion_can_be_spawned() {
    fn spawnable<T: Send>(_: impl FnOnce(&'static Bucket, &'static CancellationToken) -> T) {}
    spawnable(|bucket, stop| inspect(bucket, "shop", false, stop));
    spawnable(|bucket, stop| delete_old_alarms(bucket, "shop", stop));
    spawnable(|bucket, stop| async move {
        let plan = inspect(bucket, "shop", false, stop).await?;
        convert(bucket, "shop", plan, stop).await
    });
}

/// Seeds Apps of 1,000 and 10,000 objects, a third with an alarm and each
/// with a batch of its log, and prints what converting them takes:
/// `cargo test --bins layout::tests::timing -- --ignored --nocapture` beside
/// `devenv up`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires devenv's SeaweedFS; a measurement, not a check"]
async fn timing() {
    use object_store::aws::{AmazonS3Builder, S3ConditionalPut};
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is unset"));
    let name = format!("organism-layout-{}", std::process::id());
    let shell = |command: String| {
        let mut shell = Command::new("timeout")
            .args(["-k", "5s", "20s", &var("ORGANISM_TEST_WEED"), "shell"])
            .arg(format!("-master={}", var("ORGANISM_TEST_STORE_MASTER")))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        writeln!(shell.stdin.take().unwrap(), "{command}").unwrap();
        assert!(shell.wait().unwrap().success(), "{command}");
    };
    shell(format!("s3.bucket.create -name {name}"));
    // As `bucket::store` builds organismd's.
    let store = AmazonS3Builder::new()
        .with_bucket_name(&name)
        .with_endpoint(var("ORGANISM_TEST_S3_ENDPOINT"))
        .with_region(var("ORGANISM_TEST_S3_REGION"))
        .with_access_key_id(var("ORGANISM_TEST_S3_ACCESS_KEY_ID"))
        .with_secret_access_key(var("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"))
        .with_conditional_put(S3ConditionalPut::ETagMatch)
        .with_allow_http(true)
        .build()
        .unwrap();
    let (fence, stop) = (crate::lease::Fence::default(), CancellationToken::new());
    for objects in [1_000, 10_000] {
        let app = format!("app-{objects}");
        let seed = |n: usize| {
            let (store, app) = (&store, &app);
            async move {
                let put = async |key: String, body: String| {
                    let key = Path::from(format!("{app}/v1/{key}"));
                    store.put(&key, body.into()).await.unwrap();
                };
                let id = format!("ns{}/{n:064x}", n % 4);
                put(format!("do/{id}/own.json"), record(2, 2)).await;
                put(format!("do/{id}/log/zd/a5"), "frames".into()).await;
                if n.is_multiple_of(3) {
                    let due = log::ascending(1_767_225_600_000 + n as u64);
                    let name = if n.is_multiple_of(2) { "a name" } else { "" };
                    put(format!("alarms/n1/{due}/{id}/a1"), name.into()).await;
                }
            }
        };
        let seeded = futures::stream::iter((0..objects).map(seed));
        seeded.buffer_unordered(64).collect::<Vec<_>>().await;

        let started = std::time::Instant::now();
        let inspected = Store::new(&store, &app, &fence, &stop);
        let plan = inspect_in(&inspected, false, &NO_WAIT, MAX_KEPT)
            .await
            .unwrap();
        let inspect = started.elapsed();
        let requests = plan.requests;
        println!("{objects} objects: inspect {inspect:.2?}, {requests:?}");
        let converting = Store::new(&store, &app, &fence, &stop);
        let report = convert_in(&converting, plan).await.unwrap();
        println!(
            "{objects} objects: in all {:.2?}, {report:?}",
            started.elapsed()
        );
        assert_eq!(report.objects, objects);
        assert_eq!(report.alarms, objects.div_ceil(3));

        let started = std::time::Instant::now();
        let old = Store::new(&store, &app, &fence, &stop);
        let deleted = delete_old_alarms_in(&old, MAX_KEYS).await.unwrap();
        let requests = old.requests();
        println!(
            "{objects} objects: old index {:.2?}, {requests:?}",
            started.elapsed()
        );
        assert_eq!(deleted, report.alarms);
    }
    shell(format!("s3.bucket.delete -name {name}"));
}
