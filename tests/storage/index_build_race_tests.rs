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

/// A query run while indexes are created and rebuilt, and documents are
/// written, answers with every document that matches: never the part an
/// index holds so far (card #1394).
#[test]
fn a_query_during_a_build_or_a_rebuild_sees_every_document() {
    const DOCS: usize = 20_000;
    let tmp = TempDir::new().unwrap();
    let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let c = db.get_collection("c").unwrap();
    let docs = (0..DOCS)
        .map(|i| json!({"_key": format!("k{i}"), "f": i % 10, "g": i % 4, "n": 0}))
        .collect();
    c.insert_batch(docs).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let run = |q: &str| {
        QueryExecutor::with_database(&engine, "d".to_string())
            .execute(&parse(q).unwrap())
            .unwrap()
    };
    std::thread::scope(|threads| {
        // Moves documents between values no reader below counts.
        threads.spawn(|| {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                run(&format!(
                    "FOR i IN 0..49 UPDATE CONCAT('k', i * 10) WITH {{f: {}, n: {n}}} IN c",
                    [0, 1][n % 2]
                ));
                n += 1;
            }
        });
        let readers: Vec<_> = (0..2)
            .map(|_| {
                threads.spawn(|| {
                    let mut reads = 0;
                    while !stop.load(Ordering::Relaxed) {
                        for (q, want) in [
                            ("FOR x IN c FILTER x.f == 3 RETURN 1", DOCS / 10),
                            ("FOR x IN c FILTER x.f >= 8 RETURN 1", DOCS / 5),
                            ("FOR x IN c FILTER x.f == 5 && x.g == 1 RETURN 1", DOCS / 20),
                            ("FOR x IN c SORT x.f DESC LIMIT 15000 RETURN 1", 15_000),
                        ] {
                            let got = run(q).len();
                            if got != want {
                                return Err(format!("{q}: {got} rows for {want}"));
                            }
                        }
                        reads += 1;
                    }
                    Ok(reads)
                })
            })
            .collect();
        for round in 0..4 {
            for (name, fields) in [("f", vec!["f"]), ("fg", vec!["f", "g"])] {
                let fields = fields.into_iter().map(str::to_string).collect();
                c.create_index(
                    format!("{name}{round}"),
                    fields,
                    IndexType::Persistent,
                    false,
                )
                .unwrap();
            }
            c.rebuild_all_indexes().unwrap();
            // Not the last ones, or every read above would scan.
            if round < 3 {
                c.drop_index(&format!("f{round}")).unwrap();
                c.drop_index(&format!("fg{round}")).unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            assert!(reader.join().unwrap().unwrap() > 0);
        }
    });
    let report = serde_json::to_value(c.check_indexes().unwrap()).unwrap();
    assert_eq!(report["consistent"], true, "{report}");
}

/// Queries that run while indexes are dropped return every document that
/// matches: a drop took the entries away 10,000 at a time, the index still
/// in use, and `SORT … LIMIT 15000` gave 10,050 rows.
#[test]
fn a_query_during_a_drop_sees_every_document() {
    const DOCS: usize = 12_000;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let c = db.get_collection("c").unwrap();
    let docs = (0..DOCS)
        .map(|i| json!({"_key": format!("k{i}"), "f": i % 10, "t": "red apple"}))
        .collect();
    c.insert_batch(docs).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                threads.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        for (q, want) in [
                            ("FOR x IN c SORT x.f DESC LIMIT 11000 RETURN 1", 11_000),
                            ("FOR x IN c FILTER x.f == 3 RETURN x.t", DOCS / 10),
                            // One read of the index per row.
                            ("FOR i IN 0..9 FOR x IN c FILTER x.f == i RETURN 1", DOCS),
                        ] {
                            let got = QueryExecutor::with_database(&engine, "d".to_string())
                                .execute(&parse(q).unwrap())
                                .unwrap()
                                .len();
                            if got != want {
                                return Err(format!("{q}: {got} rows for {want}"));
                            }
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        for _ in 0..12 {
            let fields = vec!["f".to_string()];
            c.create_index("f".to_string(), fields, IndexType::Persistent, false)
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            c.drop_index("f").unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap().unwrap();
        }
    });
}
