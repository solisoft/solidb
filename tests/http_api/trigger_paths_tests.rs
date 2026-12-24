//! A trigger fires once for every committed write to its collection, by
//! whichever path the write came (card #1215): the collection API, SDBQL,
//! a transaction's commit, a batch. A write applied from another node
//! (replication) fires nothing here, nor does a rolled-back transaction.
//! Through 3.3.0 only the HTTP document handlers fired triggers.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::StorageEngine;
use solidb::transaction::IsolationLevel;
use solidb::triggers::{Trigger, TriggerEvent, TriggerHook};
use std::sync::Arc;
use tempfile::TempDir;

fn setup() -> (Arc<StorageEngine>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    storage.create_database("app".to_string()).unwrap();
    let db = storage.get_database("app").unwrap();
    db.create_collection("users".to_string(), None).unwrap();
    db.create_collection("other".to_string(), None).unwrap();
    db.create_collection("_triggers".to_string(), None).unwrap();
    storage.initialize_transactions().unwrap();
    let t = Trigger::new(
        "every".to_string(),
        "users".to_string(),
        vec![
            TriggerEvent::Insert,
            TriggerEvent::Update,
            TriggerEvent::Delete,
        ],
        "t.lua".to_string(),
    );
    db.get_collection("_triggers")
        .unwrap()
        .insert(serde_json::to_value(&t).unwrap())
        .unwrap();
    storage.set_change_hook(Arc::new(TriggerHook::new(&storage, None)));
    (storage, tmp)
}

/// The jobs created so far, as `event key`, in no set order.
fn jobs(storage: &StorageEngine) -> Vec<String> {
    let db = storage.get_database("app").unwrap();
    let Ok(jobs) = db.get_collection("_jobs") else {
        return Vec::new();
    };
    let mut out: Vec<String> = jobs
        .scan(None)
        .into_iter()
        .map(|d| {
            let v = d.to_value();
            format!(
                "{} {}",
                v["params"]["event"].as_str().unwrap_or("?"),
                v["params"]["key"].as_str().unwrap_or("?")
            )
        })
        .collect();
    out.sort();
    out
}

fn sdbql(storage: &StorageEngine, q: &str) -> Vec<Value> {
    QueryExecutor::with_database(storage, "app".to_string())
        .execute(&parse(q).unwrap())
        .unwrap()
}

#[test]
fn every_write_path_fires_the_trigger_once() {
    let (storage, _tmp) = setup();
    let users = storage
        .get_database("app")
        .unwrap()
        .get_collection("users")
        .unwrap();

    users.insert(json!({"_key": "api", "n": 1})).unwrap();
    users.update("api", json!({"n": 2})).unwrap();
    sdbql(&storage, "INSERT {_key: 'q1', n: 1} INTO users");
    sdbql(
        &storage,
        "FOR i IN 1..3 INSERT {_key: CONCAT('b', i)} INTO users",
    );
    sdbql(&storage, "UPDATE 'q1' WITH {n: 5} IN users");
    // Several documents in one write, on a collection without an index.
    sdbql(
        &storage,
        "FOR u IN users FILTER u._key IN ['b2', 'b3'] UPDATE u WITH {n: 6} IN users",
    );
    users
        .update_batch(&[
            ("b2".to_string(), json!({"n": 7})),
            ("b3".to_string(), json!({"n": 7})),
        ])
        .unwrap();
    sdbql(&storage, "REMOVE 'b1' IN users");
    users
        .insert_batch(vec![json!({"_key": "batch1"}), json!({"_key": "batch2"})])
        .unwrap();
    // Writes elsewhere fire nothing.
    sdbql(&storage, "INSERT {_key: 'x'} INTO other");

    assert_eq!(
        jobs(&storage),
        vec![
            "delete b1",
            "insert api",
            "insert b1",
            "insert b2",
            "insert b3",
            "insert batch1",
            "insert batch2",
            "insert q1",
            "update api",
            "update b2",
            "update b2",
            "update b3",
            "update b3",
            "update q1",
        ]
    );
}

#[test]
fn a_transaction_fires_at_its_commit_and_not_at_its_rollback() {
    let (storage, _tmp) = setup();
    let manager = storage.transaction_manager().unwrap();
    let users = storage.get_collection("app:users").unwrap();
    let stage = |keys: &[&str]| {
        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx_arc = manager.get(tx_id).unwrap();
        let mut tx = tx_arc.write().unwrap();
        let (wal, locks) = (manager.wal().clone(), manager.lock_manager().clone());
        for k in keys {
            users
                .insert_tx(&mut tx, &wal, &locks, json!({"_key": k}))
                .unwrap();
        }
        tx_id
    };
    let rolled = stage(&["r1"]);
    storage.rollback_transaction(rolled).unwrap();
    assert!(jobs(&storage).is_empty(), "a rollback fired");
    let committed = stage(&["t1", "t2"]);
    assert!(
        jobs(&storage).is_empty(),
        "a staged write fired before the commit"
    );
    storage.commit_transaction(committed).unwrap();
    assert_eq!(jobs(&storage), vec!["insert t1", "insert t2"]);
}

#[test]
fn a_write_applied_from_another_node_fires_nothing() {
    let (storage, _tmp) = setup();
    let users = storage
        .get_database("app")
        .unwrap()
        .get_collection("users")
        .unwrap();
    users
        .upsert_replicated(vec![("from_peer".to_string(), json!({"n": 1}))])
        .unwrap();
    assert!(jobs(&storage).is_empty(), "{:?}", jobs(&storage));
    // The same write made here fires.
    users
        .upsert_batch(vec![("here".to_string(), json!({"n": 1}))])
        .unwrap();
    assert_eq!(jobs(&storage), vec!["insert here"]);
}

/// A write made by a trigger's script fires at one more depth, and past
/// `MAX_TRIGGER_DEPTH` fires nothing: a trigger that writes its own
/// collection stops instead of running for ever.
#[test]
fn a_chain_of_triggers_stops_at_its_bound() {
    use solidb::triggers::{at_depth_on_thread, MAX_TRIGGER_DEPTH};
    let (storage, _tmp) = setup();
    let users = storage
        .get_database("app")
        .unwrap()
        .get_collection("users")
        .unwrap();
    at_depth_on_thread(3, || users.insert(json!({"_key": "deep"})).unwrap());
    let db = storage.get_database("app").unwrap();
    let job = db
        .get_collection("_jobs")
        .unwrap()
        .scan(None)
        .remove(0)
        .to_value();
    assert_eq!(job["params"]["depth"], json!(4));
    at_depth_on_thread(MAX_TRIGGER_DEPTH, || {
        users.insert(json!({"_key": "too_deep"})).unwrap()
    });
    assert_eq!(
        jobs(&storage),
        vec!["insert deep"],
        "the write at the bound fired"
    );
    // A client's write is depth 0: its job is 1.
    users.insert(json!({"_key": "client"})).unwrap();
    let depths: Vec<Value> = db
        .get_collection("_jobs")
        .unwrap()
        .scan(None)
        .into_iter()
        .map(|d| d.to_value()["params"]["depth"].clone())
        .collect();
    assert!(depths.contains(&json!(1)), "{depths:?}");
}
