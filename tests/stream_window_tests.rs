//! `CREATE STREAM` windows, end to end (card #1246): the events of a
//! window are filtered, evaluated as the stream's creator (row policy
//! included) and written to `_streams:<name>`; a stream with no RETURN
//! writes a summary; a stopped stream emits nothing more.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor, QueryPrincipal};
use solidb::storage::StorageEngine;
use solidb::stream::StreamManager;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DB: &str = "s";

fn principal(user: &str, admin: bool) -> QueryPrincipal {
    QueryPrincipal {
        user: user.into(),
        roles: vec![if admin { "admin" } else { "editor" }.into()],
        can_read: true,
        can_write: true,
        can_admin: admin,
        admin_of_database: false,
    }
}

fn setup() -> (Arc<StorageEngine>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    storage.create_database(DB.to_string()).unwrap();
    let db = storage.get_database(DB).unwrap();
    db.create_collection("orders".to_string(), None).unwrap();
    (storage, tmp)
}

fn insert(storage: &StorageEngine, key: &str, amount: i64) {
    storage
        .get_database(DB)
        .unwrap()
        .get_collection("orders")
        .unwrap()
        .insert(json!({"_key": key, "amount": amount}))
        .unwrap();
}

/// The rows of `_streams:<name>`, once `ready` holds for them (within 10 s).
async fn emitted(
    storage: &StorageEngine,
    name: &str,
    ready: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let began = Instant::now();
    loop {
        let rows = QueryExecutor::with_database(storage, DB.to_string())
            .execute(&parse(&format!("FOR r IN `_streams:{name}` RETURN r")).unwrap())
            .unwrap_or_default();
        if ready(&rows) {
            return rows;
        }
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "_streams:{name} never got there: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn keys(rows: &[Value]) -> Vec<String> {
    let mut k: Vec<String> = rows
        .iter()
        .filter_map(|r| r["k"].as_str().map(str::to_string))
        .collect();
    k.sort();
    k
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tumbling_window_emits_what_its_filter_keeps() {
    let (storage, _tmp) = setup();
    let manager = StreamManager::new(storage.clone());
    let q = parse(
        r#"CREATE STREAM hv AS FOR o IN orders FILTER o.amount > 100
           WINDOW TUMBLING (SIZE "1s") RETURN {k: o._key, a: o.amount}"#,
    )
    .unwrap();
    assert_eq!(
        manager
            .create_stream_as(DB, q.clone(), principal("root", true))
            .unwrap(),
        "hv"
    );
    // One name per database.
    let again = manager
        .create_stream_as(DB, q, principal("root", true))
        .unwrap_err()
        .to_string();
    assert!(again.contains("already exists"), "{again}");
    assert_eq!(
        manager
            .list_streams(DB)
            .iter()
            .map(|d| d.name.clone())
            .collect::<Vec<_>>(),
        vec!["hv".to_string()]
    );
    assert!(manager.list_streams("other").is_empty());

    for (k, a) in [("a", 50), ("b", 150), ("c", 300)] {
        insert(&storage, k, a);
    }
    let rows = emitted(&storage, "hv", |r| r.len() >= 2).await;
    assert_eq!(keys(&rows), ["b", "c"]);
    assert!(rows.iter().all(|r| r["emitted_at"].is_string()));

    // Stopped: later events are not emitted.
    manager.stop_stream(DB, "hv").unwrap();
    assert!(manager.list_streams(DB).is_empty());
    manager.stop_stream(DB, "hv").unwrap(); // stopping again is not an error
    insert(&storage, "d", 900);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let rows = emitted(&storage, "hv", |_| true).await;
    assert_eq!(keys(&rows), ["b", "c"], "a stopped stream emitted");
}

/// Without a RETURN, each window writes a summary with its event count. A
/// sliding window emits what arrived at its very start: it used to cut at
/// `now - size`, after its end, and dropped them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_without_return_and_sliding_windows_emit() {
    let (storage, _tmp) = setup();
    let manager = StreamManager::new(storage.clone());
    for (name, q) in [
        (
            "cnt",
            r#"CREATE STREAM cnt AS FOR o IN orders WINDOW TUMBLING (SIZE "1s")"#,
        ),
        (
            "filtered",
            r#"CREATE STREAM filtered AS FOR o IN orders FILTER o.amount > 100 WINDOW TUMBLING (SIZE "1s")"#,
        ),
        (
            "sl",
            r#"CREATE STREAM sl AS FOR o IN orders WINDOW SLIDING (SIZE "1s") RETURN {k: o._key}"#,
        ),
    ] {
        let q = parse(q).unwrap_or_else(|e| panic!("{name}: {e}"));
        manager
            .create_stream_as(DB, q, principal("root", true))
            .unwrap();
    }
    for k in ["x", "y"] {
        insert(&storage, k, 1);
    }
    let rows = emitted(&storage, "sl", |r| !r.is_empty()).await;
    assert!(keys(&rows).contains(&"x".to_string()), "{rows:?}");
    let rows = emitted(&storage, "cnt", |r| {
        r.iter()
            .any(|s| s["event_count"].as_u64().unwrap_or(0) >= 1)
    })
    .await;
    let summary = rows
        .iter()
        .find(|s| s["event_count"].as_u64().unwrap_or(0) >= 1)
        .unwrap();
    assert_eq!(summary["stream"], json!("cnt"));
    assert_eq!(summary["source"], json!("orders"));
    let filtered = emitted(&storage, "filtered", |r| !r.is_empty()).await;
    assert!(
        filtered.iter().all(|row| row["event_count"] == 0),
        "{filtered:?}"
    );
}

/// A stream sees what its creator may see: the row policy of the source
/// applies to a creator who is not an admin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_sees_what_its_creator_may_see() {
    let (storage, _tmp) = setup();
    storage
        .get_database(DB)
        .unwrap()
        .get_collection("orders")
        .unwrap()
        .set_row_policy(Some("doc.amount < 200"))
        .unwrap();
    let manager = StreamManager::new(storage.clone());
    let q = parse(
        r#"CREATE STREAM mine AS FOR o IN orders FILTER o.amount > 100
           WINDOW TUMBLING (SIZE "1s") RETURN {k: o._key}"#,
    )
    .unwrap();
    manager
        .create_stream_as(DB, q, principal("ed", false))
        .unwrap();
    for (k, a) in [("b", 150), ("c", 300)] {
        insert(&storage, k, a);
    }
    let rows = emitted(&storage, "mine", |r| !r.is_empty()).await;
    // Give a later window the chance to emit `c` if the policy failed.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let rows = if rows.len() == 1 {
        emitted(&storage, "mine", |_| true).await
    } else {
        rows
    };
    assert_eq!(keys(&rows), ["b"], "the row policy was not applied");
    manager.stop_stream(DB, "mine").unwrap();
}
