//! `FOR d IN c FILTER … LIMIT n` with a FILTER no index serves read the whole
//! collection, then cut it to n: `FILTER d.code != null LIMIT 5` took 45 ms
//! over 50,000 documents where `FILTER d.auto == false LIMIT 5` over an index
//! took 0.15 ms (card #1359). The scan now stops at the n-th document the
//! FILTER keeps. Every query is compared with the same FILTER read whole in a
//! subquery and sliced, which no LIMIT reaches.

use serde_json::{json, Value};
use solidb::parse;
use solidb::sdbql::QueryExecutor;
use solidb::storage::StorageEngine;
use std::collections::HashMap;
use tempfile::TempDir;

const DB: &str = "scan";
const DOCS: usize = 5000;
const KINDS: [&str; 3] = ["a", "b", "c"];

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("items".to_string(), None).unwrap();
    let items = db.get_collection("items").unwrap();
    let docs: Vec<Value> = (0..DOCS)
        .map(|i| {
            let mut doc = json!({
                "_key": format!("k{i:05}"),
                "n": i,
                "kind": KINDS[i % 3],
                "facts": {"code": format!("c{i}")},
            });
            // A field present on one document in four, and an object member
            // missing on one in five.
            if i % 4 == 0 {
                doc["code"] = json!(format!("C{i}"));
            }
            if i % 5 == 0 {
                doc["facts"] = json!({});
            }
            doc
        })
        .collect();
    items.insert_batch(docs).unwrap();
    (engine, tmp)
}

fn exec<'a>(engine: &'a StorageEngine, binds: &Value) -> QueryExecutor<'a> {
    let binds: HashMap<String, Value> = serde_json::from_value(binds.clone()).unwrap();
    QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), binds)
}

fn run(engine: &StorageEngine, q: &str, binds: &Value) -> Result<Vec<Value>, String> {
    exec(engine, binds)
        .execute(&parse(q).unwrap_or_else(|e| panic!("parse {q}: {e:?}")))
        .map_err(|e| e.to_string())
}

fn scanned(engine: &StorageEngine, q: &str, binds: &Value) -> usize {
    let explained = exec(engine, binds).explain(&parse(q).unwrap()).unwrap();
    explained.documents_scanned
}

#[test]
fn a_filter_no_index_serves_stops_at_the_limit() {
    let (engine, _tmp) = engine();
    let filters = [
        "d.code != null",
        "d.facts.code != null",
        "d.code == null",
        "NOT_NULL(d.code) != null",
        "d.kind != 'a' AND d.n > 100",
        "LIKE(d.facts.code, 'c1%')",
        "d.n % 7 == 3",
        "d.n >= @from",
    ];
    let binds = json!({"from": 4000});
    for filter in filters {
        for (offset, count) in [(0, 5), (3, 10), (0, 1), (40, 25)] {
            let limited =
                format!("FOR d IN items FILTER {filter} LIMIT {offset}, {count} RETURN d._key");
            let whole = format!(
                "RETURN SLICE((FOR d IN items FILTER {filter} RETURN d._key), {offset}, {count})"
            );
            let want = run(&engine, &whole, &binds).unwrap();
            let got = run(&engine, &limited, &binds).unwrap();
            assert_eq!(Value::Array(got), want[0], "{limited}");
            let read = scanned(&engine, &limited, &binds);
            assert!(read < DOCS, "{limited} read {read} documents");
        }
    }
    // Fewer matches than the LIMIT: every one of them, the whole collection
    // read.
    let few = "FOR d IN items FILTER d.n > 4990 LIMIT 50 RETURN d.n";
    assert_eq!(run(&engine, few, &json!({})).unwrap().len(), 9);
    // Whole documents, not only keys.
    let docs = run(
        &engine,
        "FOR d IN items FILTER d.code != null LIMIT 2 RETURN d",
        &json!({}),
    )
    .unwrap();
    assert_eq!(docs[1]["code"], json!("C4"));
    assert_eq!(docs[1]["facts"]["code"], json!("c4"));
}

#[test]
fn the_filter_still_fails_the_query_as_before() {
    let (engine, _tmp) = engine();
    for q in [
        "FOR d IN items FILTER d.n > @missing LIMIT 5 RETURN d._key",
        "FOR d IN items FILTER NO_SUCH_FUNCTION(d.n) LIMIT 5 RETURN d._key",
    ] {
        let limited = run(&engine, q, &json!({}));
        assert!(limited.is_err(), "{q} answered {limited:?}");
    }
    // A FILTER that fails on some documents drops them, as without the LIMIT.
    let q =
        "FOR d IN items FILTER TO_NUMBER(d.facts.code) == null OR d.n < 3 LIMIT 4 RETURN d._key";
    let whole = "RETURN SLICE((FOR d IN items FILTER TO_NUMBER(d.facts.code) == null OR d.n < 3 RETURN d._key), 0, 4)";
    assert_eq!(
        Value::Array(run(&engine, q, &json!({})).unwrap()),
        run(&engine, whole, &json!({})).unwrap()[0]
    );
}

#[test]
fn membership_preserves_values_and_position_mode() {
    let (engine, _tmp) = engine();
    let keys = json!({"keys":[0,1,1,2.0,4,8,16,32,64,128,256,512,1024,2048,4096,9007199254740993_u64,null]});
    let reference = run(
        &engine,
        "FOR d IN items FILTER (d.n+0) IN @keys SORT d.n RETURN d.n",
        &keys,
    )
    .unwrap();
    for cond in [
        "d.n IN @keys",
        "POSITION(@keys,d.n,false)",
        "CONTAINS_ARRAY(@keys,d.n)",
        "CONTAINS(@keys,d.n)",
        "INDEX_OF(@keys,d.n) >= 0",
        "POSITION(@keys,d.n,true) != -1",
    ] {
        let q = format!("FOR d IN items FILTER {cond} SORT d.n RETURN d.n");
        assert_eq!(run(&engine, &q, &keys).unwrap(), reference);
        assert!(run(&engine, &q, &json!({"keys":[]})).unwrap().is_empty());
    }
    for cond in [
        "d.n NOT IN @keys",
        "INDEX_OF(@keys,d.n) == -1",
        "0 > POSITION(@keys,d.n,true)",
    ] {
        let q = format!("FOR d IN items FILTER {cond} RETURN d.n");
        assert_eq!(
            run(&engine, &q, &keys).unwrap().len(),
            DOCS - reference.len(),
            "{q}"
        );
    }
    assert_eq!(
        run(
            &engine,
            "FOR i IN [1,2,3] RETURN POSITION(@keys,i,true)",
            &keys
        )
        .unwrap(),
        vec![json!(1), json!(3), json!(-1)]
    );
}

#[test]
fn grouped_statistics_and_filter_map() {
    let (engine, _tmp) = engine();
    let query = |s| run(&engine, s, &json!({})).unwrap();
    assert_eq!(
        query("RETURN FILTER_MAP([1,2,3], x -> x > 1, y -> y * 2)"),
        vec![json!([4, 6])]
    );
    assert_eq!(query("FOR i IN 1..5 COLLECT AGGREGATE t=TOP_K_BY(i,i%2,2), h=HISTOGRAM(i,[1,3,5]) RETURN [t,h]"),vec![json!([[1,3],[{"min":1,"max":3,"count":2},{"min":3,"max":5,"count":3}]])]);
    assert!(run(
        &engine,
        "FOR i IN 1..5 COLLECT AGGREGATE h=HISTOGRAM(i,[1,1]) RETURN h",
        &json!({})
    )
    .is_err());
    assert_eq!(query("FOR i IN 1..500 COLLECT AGGREGATE a=PERCENTILE_IF(i,50,i<=300),b=PERCENTILES_IF(i,[100,50,0,50],i<=300),c=APPROX_COUNT_DISTINCT_IF(i,i<=300),d=APPROX_PERCENTILES_IF(i,[50,100],i<=300) RETURN [a,b,c,d]"),
    query("FOR i IN 1..300 COLLECT AGGREGATE a=PERCENTILE(i,50),b=PERCENTILES(i,[100,50,0,50]),c=APPROX_COUNT_DISTINCT(i),d=APPROX_PERCENTILES(i,[50,100]) RETURN [a,b,c,d]"));
}

#[test]
fn lambda_plans_preserve_mixed_types_and_captures() {
    let (engine, _tmp) = engine();
    let data =
        json!([{"x":1}, {"x":null}, false, {}, {"x":9007199254740993_u64}, {"x":"4"}, {"x":1.5}]);
    for (fast, reference) in [
        ("MAP(@a, r -> r.x)", "MAP(@a, r -> @yes ? r.x : null)"),
        ("FILTER(@a, r -> r.x > 1)", "FILTER(@a, r -> r.x > @one)"),
        (
            "FILTER_MAP(@a, r -> r.x != null, r -> r.x * 2)",
            "FILTER_MAP(@a, r -> r.x != @missing, r -> r.x * @two)",
        ),
        ("MAP(@a, r -> r)", "MAP(@a, r -> @yes ? r : null)"),
    ] {
        let binds = json!({"a":data,"yes":true,"one":1,"two":2,"missing":null});
        let query = |expr| run(&engine, &format!("RETURN {expr}"), &binds).unwrap();
        assert_eq!(query(fast), query(reference));
    }
    assert_eq!(
        run(
            &engine,
            "FOR k IN 1..3 RETURN MAP([1,2], x -> x + k)",
            &json!({})
        )
        .unwrap(),
        vec![json!([2, 3]), json!([3, 4]), json!([4, 5])]
    );
}
