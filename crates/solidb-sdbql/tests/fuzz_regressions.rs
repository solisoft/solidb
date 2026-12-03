//! Inputs the fuzzers found slow, kept as tests (card #1178).

use std::time::{Duration, Instant};

/// A 4 KB query of nested subqueries that ran past libFuzzer's 15 s in the
/// sdbql_exec target (CI, 2026-12-03): the check that EXPLAIN opens the
/// statement walked each subquery again at every level, 5 s to parse it.
#[test]
fn a_query_the_fuzzer_found_slow_parses_soon() {
    let text = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/fuzz_sdbql_exec_timeout_726910c6.sdbql"
    ))
    .unwrap();
    let text = String::from_utf8_lossy(&text);
    let started = Instant::now();
    let parsed = solidb_sdbql::sdbql::parse(&text);
    let took = started.elapsed();
    assert!(parsed.is_ok(), "{:?}", parsed.err());
    assert!(took < Duration::from_secs(1), "parsing took {took:?}");
}

/// The same query run on an empty database answers soon, error or not: the
/// memo's checks for SAMPLE and for `COLLECT … INTO` walked each nested
/// subquery again at every level too.
#[test]
fn a_query_the_fuzzer_found_slow_runs_soon() {
    let text = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/fuzz_sdbql_exec_timeout_726910c6.sdbql"
    ))
    .unwrap();
    let query = solidb_sdbql::sdbql::parse(&String::from_utf8_lossy(&text)).unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let engine = solidb_sdbql::storage::StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("f".to_string()).unwrap();
    let started = Instant::now();
    let _ = solidb_sdbql::sdbql::QueryExecutor::with_database(&engine, "f".to_string())
        .with_timeout(Duration::from_secs(5))
        .execute(&query);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "running it took {took:?}");
}

/// A 1.2 KB query of nested `FOR … IN FOR … IN` that took the sdbql_parse
/// target past 4 GB (CI, 2026-12-03): each FOR was kept twice with a deep
/// copy of its source subquery, doubling the tree at every level.
#[test]
fn a_query_the_fuzzer_found_hungry_parses_small() {
    let text = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/fuzz_sdbql_parse_oom_9cdbee46.sdbql"
    ))
    .unwrap();
    let text = String::from_utf8_lossy(&text);
    let started = Instant::now();
    let parsed = solidb_sdbql::sdbql::parse(&text);
    let took = started.elapsed();
    println!(
        "parse: {} in {took:?}",
        if parsed.is_ok() { "ok" } else { "error" }
    );
    assert!(took < Duration::from_secs(1), "parsing took {took:?}");
}
