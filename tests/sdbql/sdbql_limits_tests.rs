//! A query too big for its bounds stops with an error, soon, and the
//! engine answers the next one (card #1189).
//!
//! Each shape that grows without bound — a huge range, a cartesian join, a
//! SORT or a COLLECT over everything, nested subqueries, a traversal of a
//! dense graph to a great depth, a FILTER that keeps nothing but runs long —
//! is run with a ceiling of 10,000 intermediate rows and a 300 ms deadline.
//! It must fail, within a few seconds, with an error that names the bound;
//! then a small query must still answer.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::StorageEngine;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DB: &str = "limits";

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    db.get_collection("c")
        .unwrap()
        .insert_batch(
            (0..500)
                .map(|i| json!({"_key": format!("k{i}"), "n": i}))
                .collect(),
        )
        .unwrap();
    // A complete graph of 12 vertices: paths multiply with depth.
    db.create_collection("v".to_string(), None).unwrap();
    db.create_collection("e".to_string(), Some("edge".to_string()))
        .unwrap();
    db.get_collection("v")
        .unwrap()
        .insert_batch((0..12).map(|i| json!({"_key": format!("{i}")})).collect())
        .unwrap();
    let mut edges = Vec::new();
    for a in 0..12 {
        for b in 0..12 {
            if a != b {
                edges.push(json!({"_from": format!("v/{a}"), "_to": format!("v/{b}")}));
            }
        }
    }
    db.get_collection("e").unwrap().insert_batch(edges).unwrap();
    (engine, tmp)
}

fn run(engine: &StorageEngine, q: &str) -> Result<Vec<Value>, String> {
    let query = parse(q).unwrap_or_else(|e| panic!("parse {q}: {e}"));
    QueryExecutor::with_database(engine, DB.to_string())
        .with_max_intermediate_rows(10_000)
        .with_timeout(Duration::from_millis(300))
        .execute(&query)
        .map_err(|e| e.to_string())
}

#[test]
fn a_query_too_big_for_its_bounds_fails_soon_and_cleanly() {
    let (engine, _tmp) = engine();
    let shapes = [
        ("a huge range", "FOR i IN 1..100000000 RETURN i"),
        (
            // Found by the sdbql_exec fuzz target: the array was built, then
            // its text compared, past the deadline.
            "a range as a value",
            "LET r = 0..8367640 RETURN r ~ 0",
        ),
        (
            "a cartesian join",
            "FOR a IN c FOR b IN c RETURN [a._key, b._key]",
        ),
        ("SORT without LIMIT", "FOR i IN 1..1000000 SORT -i RETURN i"),
        (
            "COLLECT over a million groups",
            "FOR i IN 1..1000000 COLLECT k = i RETURN k",
        ),
        (
            "a long FILTER that keeps nothing",
            "FOR i IN 1..200000000 FILTER i < 0 RETURN i",
        ),
        (
            "a deep traversal of a dense graph",
            // Paths, not vertices: 11^12 of them.
            "FOR x IN 1..12 OUTBOUND 'v/0' e OPTIONS {uniqueVertices: 'none', uniqueEdges: 'none'} RETURN x._key",
        ),
        (
            "a subquery per row of a join",
            "FOR a IN c FOR b IN c LET s = (FOR i IN 1..10 RETURN i) RETURN LENGTH(s)",
        ),
    ];
    let mut wrong = Vec::new();
    for (shape, q) in shapes {
        let started = Instant::now();
        let outcome = run(&engine, q);
        let took = started.elapsed();
        match outcome {
            Ok(rows) => wrong.push(format!("{shape}: answered {} rows ({q})", rows.len())),
            Err(e) => {
                let named = [
                    "limit", "timeout", "time", "exceed", "too many", "rows", "deadline",
                ]
                .iter()
                .any(|w| e.to_lowercase().contains(w));
                if !named {
                    wrong.push(format!("{shape}: failed without naming a bound: {e}"));
                }
            }
        }
        if took > Duration::from_secs(5) {
            wrong.push(format!(
                "{shape}: took {took:?} under a 300 ms deadline ({q})"
            ));
        }
        // The engine still answers.
        assert_eq!(
            run(&engine, "FOR d IN c FILTER d.n < 3 SORT d.n RETURN d.n").unwrap(),
            vec![json!(0), json!(1), json!(2)],
            "after {shape}"
        );
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each subquery stays under the row ceiling, but what they return is summed
/// over the query and bounded at ten times the ceiling: 3,000 subqueries of
/// 3,000 rows answered 9 million arrays, 0.6 s past a 300 ms deadline,
/// through card #1198.
#[test]
fn nested_subqueries_that_keep_rows_squared_are_bounded() {
    let (engine, _tmp) = engine();
    for q in [
        "FOR a IN 1..3000 LET inner = (FOR b IN 1..3000 RETURN [a, b]) RETURN inner",
        "FOR a IN 1..3000 RETURN (FOR b IN 1..3000 RETURN [a, b])",
        "FOR a IN 1..200 LET x = (FOR b IN 1..200 LET y = (FOR c IN 1..200 RETURN [a, b, c]) RETURN y) RETURN x",
    ] {
        let started = Instant::now();
        let e = run(&engine, q).expect_err(q);
        assert!(e.contains("row limit") || e.contains("time limit"), "{q}: {e}");
        assert!(started.elapsed() < Duration::from_secs(2), "{q}: {:?}", started.elapsed());
    }
    // Under ten times the ceiling together, they answer.
    let rows = run(
        &engine,
        "FOR a IN 1..900 LET inner = (FOR b IN 1..100 RETURN [a, b]) RETURN LENGTH(inner)",
    )
    .unwrap();
    assert_eq!(rows.len(), 900);
}

/// Within its bounds the same shapes answer: the bounds do not cut a query
/// that fits.
#[test]
fn queries_within_the_bounds_answer() {
    let (engine, _tmp) = engine();
    assert_eq!(
        run(
            &engine,
            "FOR i IN 1..9000 COLLECT WITH COUNT INTO n RETURN n"
        )
        .unwrap(),
        vec![json!(9000)]
    );
    assert_eq!(
        run(&engine, "FOR i IN 1..5000 SORT -i LIMIT 1 RETURN i").unwrap(),
        vec![json!(5000)]
    );
    assert_eq!(
        run(
            &engine,
            "FOR x IN 1..1 OUTBOUND 'v/0' e COLLECT WITH COUNT INTO n RETURN n"
        )
        .unwrap(),
        vec![json!(11)]
    );
}
