use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::bucket::Bucket;
use crate::config::{Config, Credentials};
use crate::registry::{Layout, Registry};
use crate::storage::{AppCredentials, StorageAccess};
use crate::supervisor::{Deletion, live_in};
use std::sync::Mutex;

/// A bucket that holds App shop's record alone, and may refuse to be written.
#[derive(Default)]
struct Store {
    record: Option<String>,
    writes: usize,
    refuses: bool,
}

type Shared = Arc<Mutex<Store>>;

async fn store() -> (String, Shared) {
    let store = Shared::default();
    let shared = store.clone();
    let answer = move |method: Method, body: String| async move {
        let mut store = shared.lock().unwrap();
        let (status, body) = match (method, store.refuses) {
            (Method::PUT, true) => (StatusCode::FORBIDDEN, String::new()),
            (Method::PUT, false) => {
                store.record = Some(body);
                store.writes += 1;
                (StatusCode::OK, String::new())
            }
            _ => match &store.record {
                Some(record) => (StatusCode::OK, record.clone()),
                None => (StatusCode::NOT_FOUND, String::new()),
            },
        };
        let etag = format!("\"{}\"", store.writes);
        let modified = "Fri, 01 Jan 2027 00:00:00 GMT".to_string();
        (status, [("etag", etag), ("last-modified", modified)], body)
    };
    let router = axum::Router::new().fallback(answer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router).into_future());
    (endpoint, store)
}

fn mark() -> Copying {
    Copying {
        id: "0a".into(),
        class: ClassId::new("shop", "Room"),
        operation: CopyOperation::Export,
    }
}

/// App shop, whose entry says that it is being copied, and its bucket.
async fn copied() -> (Supervisor, Shared) {
    let (endpoint, store) = store().await;
    let config = Config::parse(&format!(
        r#"{{"bucket":"own","endpoint":"{endpoint}","budget":{{"memoryMb":2048}}}}"#
    ))
    .unwrap();
    let credentials = Credentials {
        access_key_id: "test".to_string(),
        secret_access_key: "test".to_string(),
        session_token: None,
    };
    let bucket = Bucket::new(&config, &credentials).unwrap();
    let supervisor = Supervisor::new(
        StorageAccess::new(
            &config,
            Arc::new(AppCredentials::new(&config, &credentials, None).unwrap()),
        ),
        bucket.clone(),
        config.bucket.clone(),
        config.data_dir.clone(),
        config.budget.clone(),
        Registry::new(bucket),
        None,
    );
    let record = serde_json::from_value(json!({
        "app": { "name": "shop" }, "runtime": "workerd", "created": 1, "generation": 0, "port": 1,
    }));
    let mut entry = Entry::new(record.unwrap());
    entry.copying = Some(CopyState {
        mark: mark(),
        progress: None,
        held: None,
    });
    (supervisor.apps.lock().unwrap()).insert("shop".to_string(), entry);
    (supervisor, store)
}

fn stored(store: &Shared) -> Value {
    let store = store.lock().unwrap();
    serde_json::from_str(store.record.as_ref().expect("a stored record")).unwrap()
}

fn copying(supervisor: &Supervisor) -> bool {
    supervisor.apps.lock().unwrap()["shop"].copying.is_some()
}

#[test]
fn an_entry_keeps_its_mark_and_refuses_changes() {
    let record: Record = serde_json::from_value(json!({
        "app": { "name": "shop" }, "layout": Layout::of(crate::workerd::layout()),
        "created": 1, "generation": 0, "port": 1, "copying": mark(),
    }))
    .unwrap();
    let entry = Entry::new(record.clone());
    assert_eq!(entry.record().copying, Some(mark()));
    let view = serde_json::to_value(entry.view()).unwrap();
    let class = json!({ "script": "shop", "className": "Room" });
    assert_eq!(
        view["copying"],
        json!({ "class": class, "operation": "export" })
    );
    let reason = view["startError"].as_str().expect("a startError");
    assert!(reason.contains("Room objects may still run"), "{reason}");
    let apps = std::collections::BTreeMap::from([("shop".to_string(), entry)]);
    assert!(matches!(
        live_in(&apps, "shop"),
        Err(Error::Conflict(why)) if why.contains("another exclusive operation")
    ));
    // A tombstone is written only once the copy has ended.
    let tombstone = Entry::new(Record {
        deleting: true,
        ..record
    });
    assert!(tombstone.copying.is_none());
}

#[tokio::test]
async fn a_crash_restart_starts_no_marked_app() {
    let (supervisor, _) = copied().await;
    let committed = |entry: &mut Entry| {
        entry.layout = Layout::of(crate::workerd::layout());
        entry.deployed = serde_json::from_value(json!({ "workers": [] })).unwrap();
        assert!(entry.deployed.is_some());
    };
    assert!(supervisor.copied_entry("shop", 1, committed).is_ok());
    assert!(supervisor.workerd_restore_lock("shop", 1).is_none());
    assert!(supervisor.clear_copy_mark("shop", 1).await.is_ok());
    assert!(supervisor.workerd_restore_lock("shop", 1).is_some());
}

#[tokio::test]
async fn a_mark_is_written_and_cleared() {
    let (supervisor, store) = copied().await;
    let authority = Authority::default();
    let marking = supervisor.write_copy_mark("shop", 1, &authority);
    assert!(marking.await.is_ok());
    assert_eq!(stored(&store)["copying"], json!(mark()));
    assert!(copying(&supervisor));
    // A DELETE waiting for the copy has not written its tombstone yet.
    let active = |entry: &mut Entry| entry.deletion = Deletion::Active;
    assert!(supervisor.copied_entry("shop", 1, active).is_ok());
    assert!(supervisor.clear_copy_mark("shop", 1).await.is_ok());
    let record = stored(&store);
    assert!(record.get("copying").is_none(), "{record}");
    assert!(record.get("deleting").is_none(), "{record}");
    assert!(!copying(&supervisor));
}

#[tokio::test]
async fn a_mark_that_was_not_acknowledged_leaves_none() {
    let (supervisor, store) = copied().await;
    store.lock().unwrap().refuses = true;
    let authority = Authority::default();
    let marking = supervisor.write_copy_mark("shop", 1, &authority);
    assert!(marking.await.is_err());
    assert!(!copying(&supervisor));
    store.lock().unwrap().refuses = false;
    assert!(supervisor.finish_repair("shop").await.is_ok());
    let record = stored(&store);
    assert!(record.get("copying").is_none(), "{record}");
}

#[tokio::test]
async fn a_failed_clearing_write_is_repaired_without_the_mark() {
    let (supervisor, store) = copied().await;
    // A write before it may have left the marked record to restore.
    let marked = supervisor.copied_entry("shop", 1, |entry| entry.record());
    (supervisor.unrepaired.lock().unwrap()).insert("shop".into(), marked.ok().unwrap());
    store.lock().unwrap().refuses = true;
    assert!(supervisor.clear_copy_mark("shop", 1).await.is_err());
    assert!(!copying(&supervisor));
    assert!(supervisor.finish_repair("shop").await.is_err());
    store.lock().unwrap().refuses = false;
    assert!(supervisor.finish_repair("shop").await.is_ok());
    let record = stored(&store);
    assert!(record.get("copying").is_none(), "{record}");
}

/// A DELETE that waited for a copy, whose Instance may still run at its end.
#[tokio::test]
async fn a_delete_that_waited_for_a_held_app_is_refused() {
    let (supervisor, _) = copied().await;
    let deleting = |supervisor: &Supervisor| {
        let mut apps = supervisor.apps.lock().unwrap();
        let entry = apps.get_mut("shop").unwrap();
        entry.deletion = Deletion::Active;
        entry.operators.send_replace(true);
    };
    deleting(&supervisor);
    assert!(supervisor.refuse_held_delete("shop").is_ok());
    assert!(supervisor.apps.lock().unwrap()["shop"].deletion == Deletion::Active);

    assert!(supervisor.hold_copy("shop", 1, "no exit was seen").is_ok());
    assert!(matches!(
        supervisor.refuse_held_delete("shop"),
        Err(Error::Conflict(why)) if why.contains("no exit was seen")
    ));
    let apps = supervisor.apps.lock().unwrap();
    assert!(apps["shop"].deletion == Deletion::Live);
    assert!(!*apps["shop"].operators.borrow());
    assert!(apps["shop"].copying.is_some());
}
