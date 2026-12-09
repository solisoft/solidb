//! An index read that would fetch more than a quarter of the collection
//! gives way to the scan: fetching that many documents one by one from an
//! index costs more than reading them all in order (`FILTER d.state IN @s`
//! matching 40 % of 300,000 jobs: 547 ms through the index, 56 ms
//! scanned). A narrower read, a LIMIT, or an index hint keep the index.

use serde_json::{json, Value};
use solidb::parse;
use solidb::sdbql::QueryExecutor;
use solidb::storage::{IndexType, StorageEngine};
use tempfile::TempDir;

const DB: &str = "share";
/// Documents, spread over 100 buckets `b`: a bucket is 1 %.
const DOCS: usize = 8000;

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("rows".to_string(), None).unwrap();
    let rows = db.get_collection("rows").unwrap();
    let docs: Vec<Value> = (0..DOCS)
        .map(|i| json!({ "_key": format!("r{i:05}"), "b": i % 100, "c": i % 7, "n": i }))
        .collect();
    rows.insert_batch(docs).unwrap();
    rows.create_index(
        "idx_b".to_string(),
        vec!["b".into()],
        IndexType::Hash,
        false,
    )
    .unwrap();
    rows.create_index(
        "idx_c_b".to_string(),
        vec!["c".into(), "b".into()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    (engine, tmp)
}

fn run(engine: &StorageEngine, q: &str) -> Vec<Value> {
    let exec = QueryExecutor::with_database(engine, DB.to_string());
    exec.execute(&parse(q).unwrap_or_else(|e| panic!("parse {q}: {e:?}")))
        .unwrap_or_else(|e| panic!("execute {q}: {e:?}"))
}

fn access(engine: &StorageEngine, q: &str) -> String {
    let exec = QueryExecutor::with_database(engine, DB.to_string());
    exec.explain(&parse(q).unwrap())
        .unwrap()
        .collections
        .remove(0)
        .access_type
}

fn buckets(n: usize) -> String {
    serde_json::to_string(&(0..n).collect::<Vec<_>>()).unwrap()
}

/// The same rows, whatever the read: compared with a FILTER no index can
/// serve.
fn same_as_scan(engine: &StorageEngine, filter: &str, opaque: &str) {
    let fast = run(
        engine,
        &format!("FOR d IN rows {filter} SORT d.n RETURN d.n"),
    );
    let slow = run(
        engine,
        &format!("FOR d IN rows {opaque} SORT d.n RETURN d.n"),
    );
    assert_eq!(fast, slow, "{filter}");
}

#[test]
fn a_read_past_a_quarter_of_the_collection_scans() {
    let (engine, _tmp) = engine();
    for share in [30, 50, 100] {
        let filter = format!("FILTER d.b IN {}", buckets(share));
        assert_eq!(
            access(&engine, &format!("FOR d IN rows {filter} RETURN d")),
            "full_scan",
            "{share} %"
        );
        same_as_scan(
            &engine,
            &filter,
            &format!("FILTER POSITION({}, d.b + 0)", buckets(share)),
        );
        let count = run(
            &engine,
            &format!("FOR d IN rows {filter} COLLECT WITH COUNT INTO n RETURN n"),
        );
        assert_eq!(count, vec![json!(DOCS * share / 100)], "{share} %");
    }
    // A range past a quarter, and a compound read on its first field.
    assert_eq!(
        access(&engine, "FOR d IN rows FILTER d.b >= 40 RETURN d"),
        "full_scan"
    );
    same_as_scan(&engine, "FILTER d.b >= 40", "FILTER d.b + 0 >= 40");
    assert_eq!(
        access(
            &engine,
            "FOR d IN rows FILTER d.c IN [0, 1, 2, 3] AND d.b < 70 RETURN d"
        ),
        "full_scan"
    );
    same_as_scan(
        &engine,
        "FILTER d.c IN [0, 1, 2, 3] AND d.b < 70",
        "FILTER d.c + 0 IN [0, 1, 2, 3] AND d.b + 0 < 70",
    );
}

#[test]
fn a_narrower_read_keeps_the_index() {
    let (engine, _tmp) = engine();
    for share in [1, 5, 20] {
        let filter = format!("FILTER d.b IN {}", buckets(share));
        assert_eq!(
            access(&engine, &format!("FOR d IN rows {filter} RETURN d")),
            "index_lookup",
            "{share} %"
        );
        same_as_scan(
            &engine,
            &filter,
            &format!("FILTER POSITION({}, d.b + 0)", buckets(share)),
        );
    }
    assert_eq!(
        access(
            &engine,
            "FOR d IN rows FILTER d.c == 3 AND d.b == 3 RETURN d"
        ),
        "index_lookup"
    );
}

#[test]
fn a_hint_keeps_the_index_however_much_it_reads() {
    let (engine, _tmp) = engine();
    let filter = format!("FILTER d.b IN {}", buckets(60));
    for options in [
        "OPTIONS { indexHint: \"idx_b\" }",
        "OPTIONS { indexHint: \"idx_b\", forceIndexHint: true }",
    ] {
        assert_eq!(
            access(
                &engine,
                &format!("FOR d IN rows {options} {filter} RETURN d")
            ),
            "index_lookup",
            "{options}"
        );
        let hinted = run(
            &engine,
            &format!("FOR d IN rows {options} {filter} SORT d.n RETURN d.n"),
        );
        assert_eq!(hinted.len(), DOCS * 60 / 100, "{options}");
    }
}

/// `FOR … FILTER … LIMIT` gives the read its LIMIT: it stops there, so it
/// keeps the index, and both EXPLAINs say so.
#[test]
fn a_read_given_its_limit_keeps_the_index() {
    let (engine, _tmp) = engine();
    let q = format!(
        "FOR d IN rows FILTER d.b IN {} LIMIT 5 RETURN d.b",
        buckets(60)
    );
    let rows = run(&engine, &q);
    assert_eq!(rows.len(), 5);
    // Read in the index's order: the first bucket's rows.
    assert!(rows.iter().all(|b| b == &json!(0)), "{rows:?}");
    assert_eq!(access(&engine, &q), "index_lookup");
    let exec = QueryExecutor::with_database(&engine, DB.to_string());
    let plan = exec.explain_plan(&parse(&q).unwrap()).unwrap();
    assert_eq!(plan.collections[0].access_type, "index_lookup");
    // A SORT reads every match first: the scan.
    let sorted = format!(
        "FOR d IN rows FILTER d.b IN {} SORT d.n LIMIT 5 RETURN d.n",
        buckets(60)
    );
    assert_eq!(access(&engine, &sorted), "full_scan");
}
