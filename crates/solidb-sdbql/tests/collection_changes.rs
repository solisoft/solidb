use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{executor::TxWriter, parse, query_cache::cache_key_for, QueryExecutor, QueryPrincipal},
    storage::StorageEngine,
    transaction::{manager::TransactionManager, IsolationLevel},
};
use std::time::Instant;

fn setup(limit: usize) -> (tempfile::TempDir, StorageEngine) {
    let d = tempfile::tempdir().unwrap();
    let e = StorageEngine::new(d.path().to_str().unwrap()).unwrap();
    e.set_change_history_limit(limit);
    e.create_database("shop".into()).unwrap();
    let db = e.get_database("shop").unwrap();
    db.get_or_create_collection("items").unwrap();
    (d, e)
}

fn token(e: &StorageEngine) -> String {
    e.get_database("shop")
        .unwrap()
        .collection_revision("items", true)
        .unwrap()
}

const SQL: &str = "RETURN COLLECTION_CHANGES(@c,@r)";
fn changes(e: &StorageEngine, r: &str) -> Value {
    QueryExecutor::with_database_and_bind_vars(
        e,
        "shop".into(),
        [("c".into(), json!("items")), ("r".into(), json!(r))].into(),
    )
    .execute(&parse(SQL).unwrap())
    .unwrap()
    .remove(0)
}

#[test]
fn net_changes_and_scope() {
    let (_d, e) = setup(100);
    let db = e.get_database("shop").unwrap();
    let c = db.get_collection("items").unwrap();
    c.insert_batch(vec![json!({"_key":"x"}), json!({"_key":"y"})])
        .unwrap();
    let start = token(&e);
    let other = db.get_or_create_collection("other").unwrap();
    other.insert(json!({"_key":"z"})).unwrap();
    assert_eq!(
        changes(&e, &start),
        json!({"revision":start,"reset_required":false,"inserted":[],"updated":[],"deleted":[]})
    );
    c.insert_batch(vec![json!({"_key":"b"}), json!({"_key":"a"})])
        .unwrap();
    let middle = token(&e);
    c.update("b", json!({"n":2})).unwrap();
    c.delete("a").unwrap();
    c.delete("x").unwrap();
    QueryExecutor::with_database(&e, "shop".into())
        .execute(&parse("INSERT {_key:'x',n:1} INTO items").unwrap())
        .unwrap();
    c.delete("y").unwrap();
    c.upsert_replicated(vec![("replica".into(), json!({"n":4}))])
        .unwrap();
    let latest = token(&e);
    assert_eq!(
        changes(&e, &start),
        json!({"revision":latest,"reset_required":false,"inserted":["b","replica"],"updated":["x"],"deleted":["y"]})
    );
    assert_eq!(
        changes(&e, &middle),
        json!({"revision":latest,"reset_required":false,"inserted":["replica"],"updated":["b","x"],"deleted":["a","y"]})
    );
    for stale in ["", "wrong", &db.collection_revision("other", true).unwrap()] {
        assert_eq!(
            changes(&e, stale),
            json!({"revision":latest,"reset_required":true,"inserted":[],"updated":[],"deleted":[]})
        );
    }
}

#[test]
fn gaps_expiry_and_restart() {
    let (d, e) = setup(3);
    let before = token(&e);
    let db = e.get_database("shop").unwrap();
    let c = db.get_collection("items").unwrap();
    let pair = |prefix: &str| {
        c.insert_batch(vec![
            json!({"_key":format!("{prefix}1")}),
            json!({"_key":format!("{prefix}2")}),
        ])
        .unwrap();
    };
    pair("a");
    let mid = token(&e);
    pair("b");
    assert_eq!(changes(&e, &before)["reset_required"], true);
    assert_eq!(changes(&e, &mid)["inserted"], json!(["b1", "b2"]));
    let large = token(&e);
    c.insert_batch(vec![json!({"n":1}); 4]).unwrap();
    assert_eq!(changes(&e, &large)["reset_required"], true);
    let last = token(&e);
    c.truncate().unwrap();
    assert_eq!(changes(&e, &last)["reset_required"], true);
    let empty = token(&e);
    c.insert(json!({"_key":"a"})).unwrap();
    assert_eq!(changes(&e, &empty)["inserted"], json!(["a"]));
    let prior = token(&e);
    drop(c);
    db.delete_collection("items").unwrap();
    db.create_collection("items".into(), None).unwrap();
    assert_eq!(changes(&e, &prior)["reset_required"], true);
    let prior = token(&e);
    drop(db);
    drop(e);
    let reopened = StorageEngine::new(d.path().to_str().unwrap()).unwrap();
    reopened.set_change_history_limit(3);
    assert_eq!(changes(&reopened, &prior)["reset_required"], true);
}

#[test]
fn default_off_permissions_and_cache() {
    let (_d, e) = setup(0);
    let reader = QueryPrincipal::from_roles("a", vec!["viewer".into()]);
    let q = parse(SQL).unwrap();
    let binds = [("c".into(), json!("items")), ("r".into(), json!(token(&e)))].into();
    assert!(cache_key_for(&e, "shop", SQL, &q, &binds, &reader).is_none());
    let exec =
        QueryExecutor::with_database_and_bind_vars(&e, "shop".into(), binds).with_principal(reader);
    assert!(exec
        .execute(&q)
        .unwrap_err()
        .to_string()
        .contains("--change-history"));
    e.set_change_history_limit(5);
    assert_eq!(exec.execute(&q).unwrap()[0]["reset_required"], true);
    let sql = parse("RETURN COLLECTION_CHANGES('items','old')").unwrap();
    assert!(QueryExecutor::with_database(&e, "shop".into())
        .with_principal(QueryPrincipal::anonymous())
        .execute(&sql)
        .is_err());
    let db = e.get_database("shop").unwrap();
    db.get_or_create_system_collection("_env").unwrap();
    assert!(exec
        .execute(&parse("RETURN COLLECTION_CHANGES('_env','')").unwrap())
        .is_err());
    db.get_collection("items")
        .unwrap()
        .set_row_policy(Some("doc.owner == CURRENT_USER()"))
        .unwrap();
    assert!(exec.execute(&q).is_err());
}

#[test]
fn rollback_and_commit() {
    let (d, e) = setup(10);
    let manager = TransactionManager::new(d.path().join("txn.wal")).unwrap();
    let c = e
        .get_database("shop")
        .unwrap()
        .get_collection("items")
        .unwrap();
    let r = token(&e);
    for commit in [false, true] {
        let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let exec = QueryExecutor::with_database(&e, "shop".into())
            .with_transaction(TxWriter::new(manager.get(id).unwrap(), &manager));
        exec.execute(&parse("INSERT {_key:'txn'} INTO items").unwrap())
            .unwrap();
        assert!(exec
            .execute(&parse("RETURN COLLECTION_CHANGES('items','')").unwrap())
            .is_err());
        assert_eq!(changes(&e, &r)["revision"], r);
        if commit {
            let (ops, _) = manager.prepare_commit(id).unwrap();
            c.apply_transaction_operations(ops).unwrap();
            manager.finish_commit(id).unwrap();
        } else {
            manager.rollback(id).unwrap();
            assert_eq!(token(&e), r);
        }
    }
    assert_eq!(changes(&e, &r)["inserted"], json!(["txn"]));
}

#[test]
#[ignore = "local timings"]
fn timings() {
    let (_d, e) = setup(0);
    let c = e
        .get_database("shop")
        .unwrap()
        .get_collection("items")
        .unwrap();
    for limit in [0, 10000, 0] {
        e.set_change_history_limit(limit);
        let _r = token(&e);
        let mut samples = Vec::new();
        for _ in 0..22 {
            let t = Instant::now();
            for _ in 0..500 {
                c.insert(json!({"v":1})).unwrap();
            }
            samples.push(t.elapsed() / 500);
        }
        samples.remove(0);
        samples.sort();
        println!("limit {limit}: {:?} {:?}", samples[10], samples[19]);
    }
}
