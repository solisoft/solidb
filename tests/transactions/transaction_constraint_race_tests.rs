//! Constraints checked at commit while other commits race (card #1180).

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::collection::references::ForeignKeySpec;
use solidb::storage::foreign_keys::OnDelete;
use solidb::storage::{IndexType, StorageEngine};
use solidb::transaction::IsolationLevel;
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

fn engine() -> (Arc<StorageEngine>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    engine.create_database("app".to_string()).unwrap();
    engine.initialize_transactions().unwrap();
    (engine, tmp)
}

fn query(engine: &StorageEngine, q: &str) -> Vec<Value> {
    QueryExecutor::with_database(engine, "app".to_string())
        .execute(&parse(q).unwrap())
        .unwrap()
}

/// Stage `doc` into `coll` in a transaction, wait for the others, commit;
/// whether it committed.
fn insert_in_transaction(
    engine: &StorageEngine,
    coll: &str,
    doc: Value,
    barrier: &Barrier,
) -> bool {
    let manager = engine.transaction_manager().unwrap();
    let collection = engine.get_collection(&format!("app:{coll}")).unwrap();
    let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
    let staged = {
        let tx_arc = manager.get(tx_id).unwrap();
        let mut tx = tx_arc.write().unwrap();
        collection.insert_tx(
            &mut tx,
            &manager.wal().clone(),
            &manager.lock_manager().clone(),
            doc,
        )
    };
    barrier.wait();
    match staged {
        Ok(_) => engine.commit_transaction(tx_id).is_ok(),
        Err(_) => {
            let _ = engine.rollback_transaction(tx_id);
            false
        }
    }
}

/// Eight transactions insert, under eight keys, one value of a unique
/// index and commit at once: exactly one does, and the index holds it once.
#[test]
fn one_of_many_transactions_claiming_a_unique_value_commits() {
    let (engine, _tmp) = engine();
    let db = engine.get_database("app").unwrap();
    db.create_collection("users".to_string(), None).unwrap();
    let users = engine.get_collection("app:users").unwrap();
    users
        .create_index(
            "by_email".into(),
            vec!["email".into()],
            IndexType::Persistent,
            true,
        )
        .unwrap();
    for round in 0..20 {
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let (engine, barrier) = (engine.clone(), barrier.clone());
                std::thread::spawn(move || {
                    insert_in_transaction(
                        &engine,
                        "users",
                        json!({"_key": format!("r{round}t{t}"), "email": format!("same{round}@x")}),
                        &barrier,
                    )
                })
            })
            .collect();
        let committed = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(
            committed, 1,
            "round {round}: {committed} transactions committed the value"
        );
        let holders = query(
            &engine,
            &format!("FOR u IN users FILTER u.email == \"same{round}@x\" RETURN u._key"),
        );
        assert_eq!(holders.len(), 1, "round {round}: {holders:?}");
    }
    let report = users.check_indexes().unwrap();
    assert!(
        report.consistent,
        "{}",
        serde_json::to_string(&report).unwrap()
    );
}

/// A child inserted in a transaction while its parent is deleted: never
/// both. Either the child commits and the delete is refused (restrict), or
/// the delete wins and the child's commit fails; no orphan is left.
#[test]
fn a_child_and_its_parents_delete_never_both_commit() {
    let (engine, _tmp) = engine();
    let db = engine.get_database("app").unwrap();
    db.create_collection("parents".to_string(), None).unwrap();
    db.create_collection("children".to_string(), None).unwrap();
    let parents = engine.get_collection("app:parents").unwrap();
    let children = engine.get_collection("app:children").unwrap();
    let spec = ForeignKeySpec::new("parent", "parents", OnDelete::Restrict);
    children.add_foreign_key(spec.clone()).unwrap();
    let (mut child_won, mut delete_won) = (0, 0);
    for round in 0..40 {
        parents
            .insert(json!({"_key": format!("p{round}")}))
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let child = {
            let (engine, barrier) = (engine.clone(), barrier.clone());
            std::thread::spawn(move || {
                insert_in_transaction(
                    &engine,
                    "children",
                    json!({"_key": format!("c{round}"), "parent": format!("p{round}")}),
                    &barrier,
                )
            })
        };
        let removed = {
            let (engine, barrier) = (engine.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                engine
                    .get_collection("app:parents")
                    .unwrap()
                    .delete(&format!("p{round}"))
                    .is_ok()
            })
        };
        let (child_ok, removed_ok) = (child.join().unwrap(), removed.join().unwrap());
        assert!(
            !(child_ok && removed_ok),
            "round {round}: the child and the delete of its parent both committed"
        );
        child_won += child_ok as u32;
        delete_won += removed_ok as u32;
    }
    assert_eq!(children.foreign_key_orphans(&spec).unwrap().count, 0);
    assert!(child_won + delete_won > 0);
}
