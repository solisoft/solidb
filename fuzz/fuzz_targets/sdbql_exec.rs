#![no_main]

use libfuzzer_sys::fuzz_target;
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::StorageEngine;
use std::sync::OnceLock;

// Parse, then run, any query against a small database: execution must
// return Ok or Err, never panic. Time and row bounds keep a query that
// loops or multiplies rows from looking like a hang.
static ENGINE: OnceLock<(StorageEngine, tempfile::TempDir)> = OnceLock::new();

fn engine() -> &'static StorageEngine {
    &ENGINE
        .get_or_init(|| {
            let tmp = tempfile::TempDir::new().unwrap();
            let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
            engine.create_database("f".to_string()).unwrap();
            let db = engine.get_database("f").unwrap();
            db.create_collection("c".to_string(), None).unwrap();
            let c = db.get_collection("c").unwrap();
            let docs = (0..40)
                .map(|i| {
                    serde_json::json!({
                        "_key": format!("k{i}"), "n": i, "s": format!("s{}", i % 7),
                        "a": [i, null, "x"], "o": {"p": i % 3}, "f": (i as f64) / 4.0,
                    })
                })
                .collect();
            c.insert_batch(docs).unwrap();
            c.create_index(
                "n".into(),
                vec!["n".into()],
                solidb::storage::IndexType::Persistent,
                false,
            )
            .unwrap();
            (engine, tmp)
        })
        .0
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(query) = parse(text) else {
        return;
    };
    // Reads only: a fuzzed mutation would change what later inputs see.
    if query.has_mutations() {
        return;
    }
    let _ = QueryExecutor::with_database(engine(), "f".to_string())
        .with_timeout(std::time::Duration::from_millis(200))
        .with_max_intermediate_rows(10_000)
        .execute(&query);
});
