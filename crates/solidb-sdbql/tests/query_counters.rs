use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor, QueryPrincipal},
    storage::{keyspace::DocumentReads, IndexType, StorageEngine},
};
use std::sync::{atomic::AtomicBool, Arc};

fn setup() -> (tempfile::TempDir, StorageEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("shop".into()).unwrap();
    let db = engine.get_database("shop").unwrap();
    let items = db.get_or_create_collection("items").unwrap();
    items
        .insert_batch(
            (0..1024)
                .map(|i| json!({"_key":format!("d{i}"),"sku":i,"amount":1}))
                .collect(),
        )
        .unwrap();
    items
        .create_index(
            "sku".into(),
            vec!["sku".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    (dir, engine)
}

fn measured(engine: &StorageEngine, text: &str, expected: Option<u64>) -> Vec<Value> {
    let reads = Arc::new(DocumentReads::default());
    let rows = QueryExecutor::with_database(engine, "shop".into())
        .with_scan_threads(3, 10)
        .with_document_reads(Some(reads.clone()))
        .execute(&parse(text).unwrap())
        .unwrap();
    assert_eq!(reads.total(), expected, "{text}");
    rows
}

#[test]
fn actual_visits_include_nested_and_repeated_reads() {
    let (_dir, engine) = setup();
    assert_eq!(
        measured(
            &engine,
            "FOR i IN items FILTER i.sku == 14 RETURN i.amount",
            Some(1)
        ),
        [json!(1)]
    );
    assert!(measured(
        &engine,
        "FOR i IN items FILTER i.sku == -1 RETURN i",
        Some(0)
    )
    .is_empty());
    assert_eq!(
        measured(
            &engine,
            "FOR i IN items FILTER i.amount > 0 COLLECT AGGREGATE n=SUM(i.amount) RETURN n",
            Some(1024)
        ),
        [json!(1024)]
    );
    assert_eq!(
        measured(
            &engine,
            "FOR i IN items LIMIT 7 RETURN DOCUMENT('items', 'd4').amount",
            Some(14)
        )
        .len(),
        7
    );
    assert_eq!(
        measured(
            &engine,
            "RETURN (FOR i IN items FILTER i._key=='d10' RETURN i.amount)",
            Some(1)
        ),
        [json!([1])]
    );
    assert!(measured(
        &engine,
        "FOR i IN items FILTER i.amount == -5 RETURN i",
        Some(1024)
    )
    .is_empty());
    assert_eq!(
        measured(
            &engine,
            "INSERT {_key:'once'} INTO items RETURN NEW._key",
            None
        ),
        [json!("once")]
    );
}

#[test]
fn protected_rows_do_not_leak_through_counts() {
    let (_dir, engine) = setup();
    engine
        .get_database("shop")
        .unwrap()
        .get_collection("items")
        .unwrap()
        .set_row_policy(Some("doc.amount == -1"))
        .unwrap();
    for key in ["d1", "missing"] {
        let reads = Arc::new(DocumentReads::default());
        let rows = QueryExecutor::with_database(&engine, "shop".into())
            .with_principal(QueryPrincipal::from_roles("a", vec!["viewer".into()]))
            .with_document_reads(Some(reads.clone()))
            .execute(&parse(&format!("RETURN DOCUMENT('items','{key}')")).unwrap())
            .unwrap();
        assert_eq!(rows, [Value::Null]);
        assert_eq!(reads.total(), None);
    }
}

#[test]
fn cancellation_and_parallel_scans_are_statement_local() {
    let (_dir, engine) = setup();
    let q = "FOR i IN items COLLECT AGGREGATE n=SUM(i.amount) RETURN n";
    let reads = Arc::new(DocumentReads::default());
    let err = QueryExecutor::with_database(&engine, "shop".into())
        .with_document_reads(Some(reads.clone()))
        .with_cancel(Arc::new(AtomicBool::new(true)))
        .execute(&parse(q).unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    let before = reads.total();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| assert_eq!(measured(&engine, q, Some(1024)), [json!(1024)]));
            s.spawn(|| {
                assert_eq!(
                    QueryExecutor::with_database(&engine, "shop".into())
                        .execute(&parse(q).unwrap())
                        .unwrap(),
                    [json!(1024)]
                )
            });
        }
    });
    assert_eq!(reads.total(), before);
}
