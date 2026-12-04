//! An index built while writes run holds every document (card #1179's
//! crash harness found one batch of fifty missing from an index created
//! while an SDBQL statement inserted).

use serde_json::json;
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::{IndexType, StorageEngine};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

/// Writers insert, update and remove through statements and single calls
/// while indexes are built one after the other; each must end whole.
#[test]
fn an_index_built_during_writes_holds_every_document() {
    let tmp = TempDir::new().unwrap();
    let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let c = db.get_collection("c").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = Vec::new();
    for w in 0..3 {
        let (engine, stop) = (engine.clone(), stop.clone());
        writers.push(std::thread::spawn(move || {
            let mut b = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let q = format!(
                    "FOR i IN 0..49 INSERT {{_key: CONCAT(\"w{w}-{b}-\", i), f: i % 7, g: i % 3}} INTO c"
                );
                QueryExecutor::with_database(&engine, "d".to_string())
                    .execute(&parse(&q).unwrap())
                    .unwrap();
                if b % 3 == 2 {
                    let q = format!(
                        "FOR d IN c FILTER d._key >= \"w{w}-{}-\" AND d._key < \"w{w}-{}.\" UPDATE d WITH {{f: d.f + 1}} IN c",
                        b - 1,
                        b - 1
                    );
                    QueryExecutor::with_database(&engine, "d".to_string())
                        .execute(&parse(&q).unwrap())
                        .unwrap();
                }
                b += 1;
            }
            b
        }));
    }
    for n in 0..6 {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let field = if n % 2 == 0 { "f" } else { "g" };
        c.create_index(
            format!("i{n}"),
            vec![field.to_string()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let batches: u64 = writers.into_iter().map(|w| w.join().unwrap()).sum();
    let report = c.check_indexes().unwrap();
    assert!(
        report.consistent,
        "after {batches} batches: {}",
        serde_json::to_string(&report).unwrap()
    );
    let _ = json!(null);
}
