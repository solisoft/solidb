use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, query_cache::cache_key_for, QueryExecutor, QueryPrincipal},
    storage::StorageEngine,
    transaction::{manager::TransactionManager, IsolationLevel},
};
use std::time::Instant;

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let reader = QueryPrincipal::from_roles("a", vec!["viewer".into()]);
    let executor =
        QueryExecutor::with_database(&engine, "xl".into()).with_principal(reader.clone());
    let q = parse("RETURN COLLECTION_REVISION('actions')").unwrap();
    let measure = |label: &str, repeats: u32, mut run: Box<dyn FnMut() + '_>| {
        let mut times = Vec::new();
        for i in 0..22 {
            let t = Instant::now();
            for _ in 0..repeats {
                run();
            }
            if i > 0 {
                times.push(t.elapsed() / repeats);
            }
        }
        times.sort();
        println!("{label} {:?} {:?}", times[10], times[19]);
    };
    let insert = || {
        c.insert(json!({"v":1})).unwrap();
    };
    measure("insert", 1000, Box::new(insert));
    executor.execute(&q).unwrap();
    measure("tracked insert", 1000, Box::new(insert));
    measure(
        "revision",
        1000,
        Box::new(|| {
            executor.execute(&q).unwrap();
        }),
    );
    for _ in 0..364 {
        c.insert_batch(vec![json!({"v":1}); 1000]).unwrap();
    }
    assert_eq!(c.count(), 408_000);
    measure(
        "revision XL",
        1000,
        Box::new(|| {
            executor.execute(&q).unwrap();
        }),
    );
    let b: Vec<_> = (1..=42260)
        .map(|i| json!(format!("xl20-P{i:06}")))
        .collect();
    let a = Value::Array(b.iter().rev().cloned().collect());
    let exec = QueryExecutor::with_database_and_bind_vars(
        &engine,
        "xl".into(),
        [("a".into(), a), ("b".into(), Value::Array(b))].into(),
    )
    .with_principal(reader);
    let combined = parse("RETURN [COLLECTION_REVISION('actions'), @a ALL IN @b]").unwrap();
    let expected = json!([token(&engine), true]);
    measure(
        "combined XL",
        1,
        Box::new(|| {
            assert_eq!(exec.execute(&combined).unwrap()[0], expected);
        }),
    );
}

fn token(engine: &StorageEngine) -> Value {
    let exec = QueryExecutor::with_database(engine, "xl".into());
    let result = exec
        .execute(&parse("RETURN COLLECTION_REVISION('actions')").unwrap())
        .unwrap();
    assert!(result[0].is_string());
    result[0].clone()
}

#[test]
fn scoped_visible_changes_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live");
    let backup = dir.path().join("checkpoint");
    let open = || StorageEngine::new(path.to_str().unwrap()).unwrap();
    let engine = open();
    for db in ["xl", "other"] {
        engine.create_database(db.into()).unwrap();
        engine
            .get_database(db)
            .unwrap()
            .create_collection("actions".into(), None)
            .unwrap();
    }
    let db = engine.get_database("xl").unwrap();
    let c = db.get_collection("actions").unwrap();
    let previous = token(&engine);
    let other = engine.get_database("other").unwrap();
    assert_ne!(
        previous,
        json!(other.collection_revision("actions", true).unwrap())
    );
    other
        .get_collection("actions")
        .unwrap()
        .insert(json!({}))
        .unwrap();
    db.get_or_create_collection("_sessions")
        .unwrap()
        .insert(json!({}))
        .unwrap();
    assert_eq!(token(&engine), previous);
    let mut seen = std::collections::HashSet::from([previous.as_str().unwrap().to_owned()]);
    let mut changed = || {
        let now = token(&engine);
        assert!(seen.insert(now.as_str().unwrap().to_owned()));
        assert_eq!(token(&engine), now);
    };
    c.insert(json!({"_key":"x","v":1})).unwrap();
    changed();
    c.update("x", json!({"v":2})).unwrap();
    changed();
    c.delete("x").unwrap();
    changed();
    c.insert_batch(vec![json!({"_key":"bulk1"}), json!({"_key":"bulk2"})])
        .unwrap();
    changed();
    let raw = solidb_sdbql::storage::raw_write::canonical_document(
        &rmp_serde::to_vec_named(&json!({"v":1})).unwrap(),
        0,
    )
    .unwrap();
    c.insert_batch_raw(&c.raw_write_ready().unwrap(), &[raw])
        .unwrap()
        .unwrap();
    changed();
    c.truncate().unwrap();
    changed();
    c.upsert_replicated(vec![("replica".into(), json!({"v":1}))])
        .unwrap();
    changed();
    let exec = QueryExecutor::with_database(&engine, "xl".into());
    exec.execute(&parse("INSERT { _key: 'sdbql' } INTO actions").unwrap())
        .unwrap();
    changed();
    let manager = TransactionManager::new(dir.path().join("txn.wal")).unwrap();
    let stage = || {
        let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        c.insert_tx(
            &mut manager.get(id).unwrap().write().unwrap(),
            manager.wal(),
            manager.lock_manager(),
            json!({"_key":"txn","v":1}),
        )
        .unwrap();
        id
    };
    let before = token(&engine);
    let id = stage();
    assert_eq!(token(&engine), before);
    manager.rollback(id).unwrap();
    assert_eq!(token(&engine), before);
    assert!(c.get("txn").is_err());
    let id = stage();
    let (operations, _) = manager.prepare_commit(id).unwrap();
    assert_eq!(token(&engine), before);
    c.apply_transaction_operations(operations).unwrap();
    manager.finish_commit(id).unwrap();
    changed();
    engine.create_checkpoint(&backup).unwrap();
    db.delete_collection("actions").unwrap();
    assert!(exec
        .execute(&parse("RETURN COLLECTION_REVISION('actions')").unwrap())
        .is_err());
    db.create_collection("actions".into(), None).unwrap();
    changed();
    drop(exec);
    drop((c, db, other, engine));
    let restarted = open();
    assert!(seen.insert(token(&restarted).as_str().unwrap().to_owned()));
    let restored = StorageEngine::new(backup.to_str().unwrap()).unwrap();
    assert!(restored
        .get_database("xl")
        .unwrap()
        .get_collection("actions")
        .unwrap()
        .get("txn")
        .is_ok());
    assert!(seen.insert(token(&restored).as_str().unwrap().to_owned()));
}

#[test]
fn concurrent_change_prevents_publication() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let c = engine
        .get_database("xl")
        .unwrap()
        .get_or_create_collection("actions")
        .unwrap();
    c.insert(json!({"_key":"first","v":1})).unwrap();
    c.insert(json!({"_key":"second","v":2})).unwrap();
    let r1 = token(&engine);
    let value = |key| c.get(key).unwrap().to_value()["v"].as_i64().unwrap();
    let aggregate = std::thread::scope(|s| {
        let first = value("first");
        s.spawn(|| c.update("first", json!({"v":10})).unwrap())
            .join()
            .unwrap();
        first + value("second")
    });
    let r2 = token(&engine);
    assert_ne!(aggregate, value("first") + value("second"));
    assert_eq!((r1 == r2).then_some(aggregate), None);
}

#[test]
fn permissions_and_cache() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let reader = QueryPrincipal::from_roles("a", vec!["viewer".into()]);
    let binds = |name: &str| [("c".into(), json!(name))].into();
    for sql in [
        "RETURN COLLECTION_REVISION('actions')",
        "RETURN collection_revision(@c)",
        "RETURN FIRST((FOR x IN [1] RETURN COLLECTION_REVISION(@c)))",
    ] {
        let q = parse(sql).unwrap();
        assert!(cache_key_for(&engine, "xl", sql, &q, &binds("actions"), &reader).is_none());
        let exec = |principal| {
            QueryExecutor::with_database_and_bind_vars(&engine, "xl".into(), binds("actions"))
                .with_principal(principal)
                .execute(&q)
        };
        assert_eq!(exec(reader.clone()).unwrap(), [token(&engine)]);
        assert!(exec(QueryPrincipal::anonymous()).is_err());
    }
    db.get_or_create_system_collection("_env").unwrap();
    let read = |sql: &str, name: &str| {
        QueryExecutor::with_database_and_bind_vars(&engine, "xl".into(), binds(name))
            .with_principal(reader.clone())
            .execute(&parse(sql).unwrap())
    };
    assert!(read("RETURN COLLECTION_REVISION('_env')", "actions").is_err());
    assert!(read("RETURN COLLECTION_REVISION(@c)", "_env").is_err());
    c.set_row_policy(Some("doc.owner == CURRENT_USER()"))
        .unwrap();
    assert!(read("RETURN COLLECTION_REVISION(@c)", "actions").is_err());
    assert!(read("RETURN COLLECTION_REVISION('actions')", "actions").is_err());
}
