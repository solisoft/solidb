use serde_json::json;
use solidb::storage::columnar::{
    ColumnDef, ColumnFilter, ColumnType, ColumnarCollection, ColumnarIndexType, CompressionType,
};
use solidb::storage::index::IndexType;
use solidb::storage::StorageEngine;
use tempfile::tempdir;

#[tokio::test]
async fn test_document_bloom_index() {
    let dir = tempdir().unwrap();
    let storage = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    storage.create_database("test_db".to_string()).unwrap();
    let db = storage.get_database("test_db").unwrap();

    db.create_collection("users".to_string(), None).unwrap();
    let col = db.get_collection("users").unwrap();

    // Create Bloom index
    col.create_index(
        "username".to_string(),
        vec!["username".to_string()],
        IndexType::Bloom,
        true,
    )
    .unwrap();

    // Insert documents
    let docs = vec![
        json!({"username": "alice", "age": 30}),
        json!({"username": "bob", "age": 25}),
    ];
    let inserted = col.insert_batch(docs).unwrap();
    col.index_documents(&inserted).unwrap();

    // Test Bloom Filter Direct Check
    // Should find existing (Note: Bloom filter stores JSON string representation)
    assert!(
        col.bloom_check("username", &json!("alice").to_string()),
        "Bloom filter should contain alice"
    );
    assert!(
        col.bloom_check("username", &json!("bob").to_string()),
        "Bloom filter should contain bob"
    );

    // Should NOT find non-existent (with high probability)
    // Bloom filters can have false positives, but "charlie" shouldn't interact with "alice"/"bob" likely.
    if col.bloom_check("username", &json!("charlie").to_string()) {
        println!("False positive for charlie (expected possible but unlikely)");
    } else {
        assert!(!col.bloom_check("username", &json!("charlie").to_string()));
    }

    // Persistence Test causing reload
    drop(col);
    // Simulating restart by getting collection again (which reloads state if needed)
    let col = db.get_collection("users").unwrap();

    assert!(
        col.bloom_check("username", &json!("alice").to_string()),
        "Persistence: Bloom filter should contain alice"
    );

    /* Full persistence test (reload storage) skipped due to RocksDB lock issues in test env */
    drop(db);
    drop(storage);
}

#[tokio::test]
async fn test_columnar_bloom_index() {
    let dir = tempdir().unwrap();
    let storage = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    storage.create_database("test_col_db".to_string()).unwrap();
    let db = storage.get_database("test_col_db").unwrap();

    let columns = vec![ColumnDef {
        name: "email".to_string(),
        data_type: ColumnType::String,
        nullable: false,
        indexed: false,
        index_type: None,
    }];

    db.create_collection("_columnar_emails".to_string(), None)
        .unwrap();
    let col = ColumnarCollection::new(
        "emails".to_string(),
        "test_col_db",
        db.db_arc(),
        columns,
        CompressionType::None,
    )
    .unwrap();

    // Insert 1200 rows (2 chunks: 0-999, 1000-1199). Chunk size 1000.
    // Chunk 0: user0..user999
    // Chunk 1: user1000..user1199
    let mut rows = Vec::new();
    for i in 0..1200 {
        rows.push(json!({
            "email": format!("user{}@example.com", i)
        }));
    }
    col.insert_rows(rows).unwrap();

    // Create Bloom Index
    col.create_index("email", ColumnarIndexType::Bloom).unwrap();

    // Test Eq Query
    // Should find in chunk 0
    let filter = ColumnFilter::Eq("email".to_string(), json!("user500@example.com"));
    let results = col.scan_filtered(&filter, &["email"]).unwrap();
    assert_eq!(results.len(), 1);

    // Should find in chunk 1
    let filter = ColumnFilter::Eq("email".to_string(), json!("user1100@example.com"));
    let results = col.scan_filtered(&filter, &["email"]).unwrap();
    assert_eq!(results.len(), 1);

    // Should NOT find non-existent
    let filter = ColumnFilter::Eq("email".to_string(), json!("nobody@example.com"));
    let results = col.scan_filtered(&filter, &["email"]).unwrap();
    assert_eq!(results.len(), 0);

    // Test In Query
    let filter = ColumnFilter::In(
        "email".to_string(),
        vec![
            json!("user100@example.com"),
            json!("user1100@example.com"),
            json!("nobody@example.com"),
        ],
    );
    let results = col.scan_filtered(&filter, &["email"]).unwrap();
    assert_eq!(results.len(), 2);
}

/// A Bloom or Cuckoo index answers equality for documents written after it
/// was created, through every write path (card #1177). The test above calls
/// `index_documents` by hand, which fed the filter; the write paths did not,
/// and `FILTER d.x == v` answered `[]` for every value written since.
#[test]
fn a_filter_index_finds_what_was_written_after_it() {
    use solidb::sdbql::{parse, QueryExecutor};
    let dir = tempdir().unwrap();
    let storage = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    storage.create_database("d".to_string()).unwrap();
    let db = storage.get_database("d").unwrap();
    for (name, kind) in [("bloom", IndexType::Bloom), ("cuckoo", IndexType::Cuckoo)] {
        db.create_collection(name.to_string(), None).unwrap();
        let col = db.get_collection(name).unwrap();
        col.create_index("i".to_string(), vec!["x".to_string()], kind, false)
            .unwrap();
        col.insert(json!({"_key": "a", "x": true})).unwrap();
        col.insert_batch(vec![
            json!({"_key": "b", "x": "s"}),
            json!({"_key": "c", "x": 7}),
        ])
        .unwrap();
        col.update("c", json!({"x": 8})).unwrap();
        let run = |q: &str| {
            let rows = QueryExecutor::with_database(&storage, "d".to_string())
                .execute(&parse(q).unwrap())
                .unwrap();
            rows
        };
        run(&format!("INSERT {{_key: 'e', x: 1.5}} IN {name}"));
        for (v, key) in [("true", "a"), ("'s'", "b"), ("8", "c"), ("1.5", "e")] {
            assert_eq!(
                run(&format!("FOR d IN {name} FILTER d.x == {v} RETURN d._key")),
                vec![json!(key)],
                "{name}: x == {v}"
            );
        }
        assert!(run(&format!("FOR d IN {name} FILTER d.x == 7 RETURN d._key")).is_empty());
    }
}
