//! A full-scan `FOR … [FILTER | LET]* COLLECT …` is folded while the
//! collection is read (`execution::scan_collect`), instead of materialising
//! every document as a row first. These tests run each query both ways —
//! `with_streaming_collect(true)` against `(false)`, the materialising path —
//! on the same data and require the same answer, error included; check that
//! the streaming path is the one that ran (EXPLAIN says so); and check that it
//! holds O(groups) rows: under a row ceiling far below the collection's size,
//! it answers where the materialising path is stopped by the ceiling.

use serde_json::{json, Value};
use solidb::sdbql::QueryPrincipal;
use solidb::storage::StorageEngine;
use solidb::{parse, BindVars, QueryExecutor};
use tempfile::TempDir;

const DB: &str = "db";
const FOLDED: &str = "COLLECT folded into the scan";

/// Group keys of every kind, including the pairs `==` holds equal (`1` and
/// `1.0`, `-0.0` and `0`, `[1, 2]` and `[1.0, 2]`, missing and null) and the
/// ones it does not (`1` and `"1"`); values SUM / AVG / MIN / MAX must skip or
/// order (null, strings, booleans, arrays, objects, overflowing floats).
fn mixed_docs() -> Vec<Value> {
    let keys = [
        json!(null),
        json!(1),
        json!(1.0),
        json!(2),
        json!(-0.0),
        json!(0),
        json!("a"),
        json!("b"),
        json!("1"),
        json!(true),
        json!(false),
        json!([1, 2]),
        json!([1.0, 2]),
        json!({"x": 1}),
        json!({"x": 1.0}),
    ];
    let values = [
        json!(10),
        json!(2.5),
        json!(null),
        json!("5"),
        json!(true),
        json!([1]),
        json!({"a": 1}),
        json!(-3),
        json!(1e308),
        json!(7),
        json!("zz"),
    ];
    let mut docs = Vec::new();
    let ints = [json!(12), json!(10.0), json!(null), json!(3), json!("x")];
    for n in 0..66usize {
        let (v, i, t) = (
            &values[n % values.len()],
            &ints[n % 5],
            ["red", "blue"][n % 2],
        );
        let mut doc = json!({
            "_key": format!("d{n:03}"),
            "v": v,
            "i": i,
            "t": t,
            "nested": {"deep": n % 3, "list": [n, n + 1]},
            "padding": "p".repeat(40),
        });
        // Every seventh document has no `k` at all.
        if n % 7 != 3 {
            doc["k"] = keys[n % keys.len()].clone();
        }
        if n % 11 == 0 {
            doc["a.b"] = json!("literal");
        } else if n % 11 == 1 {
            doc["a"] = json!({"b": "path"});
        }
        docs.push(doc);
    }
    docs
}

fn engine_with(docs: Vec<Value>) -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    db.get_collection("c").unwrap().insert_batch(docs).unwrap();
    db.create_collection("users".to_string(), None).unwrap();
    db.get_collection("users")
        .unwrap()
        .insert_batch(vec![
            json!({"_key": "u1", "name": "Ann", "k": 1}),
            json!({"_key": "u2", "name": "Bob", "k": "a"}),
            json!({"_key": "u3", "name": "Cy", "k": null}),
            json!({"_key": "u4", "name": "Di", "k": "none"}),
        ])
        .unwrap();
    (engine, tmp)
}

fn executor<'a>(engine: &'a StorageEngine, stream: bool, binds: &BindVars) -> QueryExecutor<'a> {
    QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), binds.clone())
        .with_streaming_collect(stream)
}

fn run(
    engine: &StorageEngine,
    q: &str,
    stream: bool,
    binds: &BindVars,
) -> Result<Vec<Value>, String> {
    let query = parse(q).unwrap_or_else(|e| panic!("parse {q}: {e}"));
    executor(engine, stream, binds)
        .execute(&query)
        .map_err(|e| e.to_string())
}

/// Whether EXPLAIN (analyze) says the scan was folded into the COLLECT.
fn folded(engine: &StorageEngine, q: &str, binds: &BindVars) -> bool {
    let query = parse(q).unwrap();
    executor(engine, true, binds)
        .explain(&query)
        .unwrap()
        .warnings
        .iter()
        .any(|w| w.contains(FOLDED))
}

/// The query's answer, after checking the streaming path gives exactly the
/// materialising path's (order and errors included) and that it is the
/// path that ran.
fn same_with(engine: &StorageEngine, q: &str, binds: &BindVars) -> Result<Vec<Value>, String> {
    let streamed = run(engine, q, true, binds);
    let materialised = run(engine, q, false, binds);
    assert_eq!(streamed, materialised, "{q}");
    if streamed.is_ok() {
        assert!(folded(engine, q, binds), "not folded: {q}");
    }
    streamed
}

fn same(engine: &StorageEngine, q: &str) -> Vec<Value> {
    same_with(engine, q, &BindVars::new()).unwrap_or_else(|e| panic!("{q}: {e}"))
}

#[test]
fn group_keys_of_every_kind() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let groups = same(
        &engine,
        "FOR d IN c COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}",
    );
    // Missing and null are one group; 1 and 1.0, -0.0 and 0, [1, 2] and
    // [1.0, 2], {x: 1} and {x: 1.0} are one each; "1" is its own. In AQL
    // order: null, false, true, numbers, strings, arrays, objects.
    let keys: Vec<Value> = groups.iter().map(|g| g["k"].clone()).collect();
    assert_eq!(keys.len(), 11, "{groups:?}");
    assert_eq!(keys[0], Value::Null);
    assert_eq!(keys[1], json!(false));
    assert_eq!(keys[2], json!(true));
    assert_eq!(&keys[6..9], &[json!("1"), json!("a"), json!("b")]);
    let total: i64 = groups.iter().map(|g| g["n"].as_i64().unwrap()).sum();
    assert_eq!(total, 66);

    same(&engine, "FOR d IN c COLLECT k = d.k RETURN k");
    same(&engine, "FOR d IN c COLLECT k = d.k, t = d.t RETURN [k, t]");
    same(
        &engine,
        "FOR d IN c COLLECT k = d.nested.deep, t = d.t WITH COUNT INTO n RETURN {k, t, n}",
    );
    same(
        &engine,
        "FOR d IN c COLLECT l = d.nested.list[0] % 4 RETURN l",
    );
    same(&engine, "FOR d IN c COLLECT k = d._key RETURN k");
}

#[test]
fn every_aggregate_over_mixed_values() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let aggregates = "n = COUNT(), cn = COUNT(d.v), len = LENGTH(d.v), s = SUM(d.v), \
         a = AVG(d.v), mn = MIN(d.v), mx = MAX(d.v), cd = COUNT_DISTINCT(d.v), \
         u = UNIQUE(d.v), su = SORTED_UNIQUE(d.v), l = COLLECT_LIST(d.v), \
         var = VARIANCE(d.v), vs = VARIANCE_SAMPLE(d.v), sd = STDDEV(d.v), \
         sds = STDDEV_SAMPLE(d.v), med = MEDIAN(d.v), ba = BIT_AND(d.i), \
         bo = BIT_OR(d.i), bx = BIT_XOR(d.i), mi = MIN(d.i), mxs = MAX(d.t), \
         pc = PERCENTILE(d.v, 75), pi = QUANTILE(d.v, 30, 'interpolation'), \
         ac = APPROX_COUNT_DISTINCT(d.v)";
    for q in [
        format!("FOR d IN c COLLECT k = d.k AGGREGATE {aggregates} RETURN MERGE({{k}}, {{n, cn, len, s, a, mn, mx, cd, u, su, l, var, vs, sd, sds, med, ba, bo, bx, mi, mxs, pc, pi, ac}})"),
        format!("FOR d IN c COLLECT AGGREGATE {aggregates} RETURN {{n, cn, len, s, a, mn, mx, cd, u, su, l, var, vs, sd, sds, med, ba, bo, bx, mi, mxs, pc, pi, ac}}"),
        format!("FOR d IN c COLLECT t = d.t AGGREGATE {aggregates} RETURN {{t, n, s, a, mn, mx, l}}"),
    ] {
        same(&engine, &q);
    }

    // SUM of an empty group is 0, AVG null; with no group variable an
    // empty input still yields its one row.
    let empty = same(
        &engine,
        "FOR d IN c FILTER d.v == 'nothing' COLLECT AGGREGATE s = SUM(d.v), a = AVG(d.v), \
         m = MIN(d.v), n = COUNT() RETURN {s, a, m, n}",
    );
    assert_eq!(empty, vec![json!({"s": 0, "a": null, "m": null, "n": 0})]);
    assert_eq!(
        same(
            &engine,
            "FOR d IN c FILTER false COLLECT WITH COUNT INTO n RETURN n"
        ),
        vec![json!(0)]
    );
    assert!(same(&engine, "FOR d IN c FILTER false COLLECT k = d.k RETURN k").is_empty());

    // Overflowing SUM is null, as JSON has no infinity.
    let overflow = same(
        &engine,
        "FOR d IN c FILTER d.v > 1000000000 COLLECT AGGREGATE s = SUM(d.v) RETURN s",
    );
    assert_eq!(overflow, vec![Value::Null]);
}

#[test]
fn filters_lets_and_bind_variables() {
    let (engine, _tmp) = engine_with(mixed_docs());
    same(
        &engine,
        "FOR d IN c FILTER IS_NUMBER(d.v) COLLECT k = d.k AGGREGATE s = SUM(d.v) RETURN {k, s}",
    );
    same(
        &engine,
        "FOR d IN c FILTER d.t == 'red' FILTER d.v != null COLLECT WITH COUNT INTO n RETURN n",
    );
    same(
        &engine,
        "FOR d IN c LET x = IS_NUMBER(d.v) ? d.v * 2 : 0 FILTER x > 2 LET y = x + 1 \
         COLLECT t = d.t AGGREGATE s = SUM(y), m = MAX(x) RETURN {t, s, m}",
    );
    // A FILTER that reads a name a later LET binds sees it unbound.
    same_with(
        &engine,
        "FOR d IN c FILTER y == null LET y = d.v COLLECT WITH COUNT INTO n RETURN n",
        &BindVars::new(),
    )
    .ok();
    // A FILTER whose condition fails to evaluate drops the row.
    same(
        &engine,
        "FOR d IN c FILTER d.v.missing.deep[0] > 1 COLLECT WITH COUNT INTO n RETURN n",
    );
    let mut binds = BindVars::new();
    binds.insert("min".to_string(), json!(2));
    binds.insert("tag".to_string(), json!("blue"));
    same_with(
        &engine,
        "FOR d IN c FILTER d.v >= @min AND d.t == @tag COLLECT k = d.k \
         AGGREGATE s = SUM(d.v) RETURN {k, s}",
        &binds,
    )
    .unwrap();
    // `doc["a.b"]` reads that key, or the path a → b where there is none.
    let dotted = same(
        &engine,
        "FOR d IN c COLLECT x = d[\"a.b\"] WITH COUNT INTO n RETURN {x, n}",
    );
    assert!(
        dotted.contains(&json!({"x": "literal", "n": 6})),
        "{dotted:?}"
    );
    assert!(dotted.contains(&json!({"x": "path", "n": 6})), "{dotted:?}");
    // A subquery in the FILTER: whole documents, still folded.
    same(
        &engine,
        "FOR d IN c FILTER d.k IN (FOR u IN users RETURN u.k) \
         COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}",
    );
    // Whole documents, used as such.
    same(
        &engine,
        "FOR d IN c FILTER HAS(d, 'k') COLLECT n = LENGTH(ATTRIBUTES(d)) RETURN n",
    );
}

/// `d["a.b"]` reads the key "a.b", or the path a → b where there is none.
/// A scan that decodes only the fields a query reads (not a COLLECT here)
/// used to keep "a.b" and drop "a", so the path read null.
#[test]
fn a_projected_scan_reads_dotted_keys() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let binds = BindVars::new();
    let path = run(
        &engine,
        "FOR d IN c FILTER d[\"a.b\"] == 'path' RETURN d._key",
        true,
        &binds,
    )
    .unwrap();
    assert_eq!(path.len(), 6, "{path:?}");
    let literal = run(
        &engine,
        "FOR d IN c FILTER d[\"a.b\"] == 'literal' RETURN d._key",
        true,
        &binds,
    )
    .unwrap();
    assert_eq!(literal.len(), 6, "{literal:?}");
}

#[test]
fn into_keep_and_projections() {
    let (engine, _tmp) = engine_with(mixed_docs());
    same(&engine, "FOR d IN c COLLECT t = d.t INTO g RETURN {t, g}");
    same(
        &engine,
        "FOR d IN c COLLECT k = d.k INTO keys = d._key RETURN {k, keys}",
    );
    same(
        &engine,
        "LET base = 1 FOR d IN c LET v = d.v COLLECT t = d.t INTO g KEEP v RETURN {t, g}",
    );
    same(
        &engine,
        "LET base = 1 FOR d IN c COLLECT t = d.t INTO g RETURN {t, g}",
    );
    // KEEP of a name not in scope is an error, on both paths.
    let err = same_with(
        &engine,
        "FOR d IN c COLLECT t = d.t INTO g KEEP nope RETURN g",
        &BindVars::new(),
    )
    .unwrap_err();
    assert!(err.contains("KEEP variable"), "{err}");
}

#[test]
fn after_the_collect() {
    let (engine, _tmp) = engine_with(mixed_docs());
    same(
        &engine,
        "FOR d IN c COLLECT k = d.k WITH COUNT INTO n SORT n DESC, k LIMIT 3 RETURN {k, n}",
    );
    same(
        &engine,
        "FOR d IN c COLLECT t = d.t AGGREGATE n = COUNT() LET half = n / 2 FILTER half > 1 \
         RETURN {t, half}",
    );
    same(
        &engine,
        "FOR d IN c COLLECT t = d.t AGGREGATE n = COUNT() \
         FOR u IN users FILTER u.k == 1 RETURN {t, n, u: u.name}",
    );
    // A pre-FOR binding is out of scope after the COLLECT, on both paths.
    let _ = same_with(
        &engine,
        "LET x = 5 FOR d IN c COLLECT t = d.t RETURN {t, x}",
        &BindVars::new(),
    );
    // Errors are the same error.
    assert!(same_with(
        &engine,
        "FOR d IN c COLLECT t = d.t AGGREGATE s = NOPE(d.v) RETURN s",
        &BindVars::new(),
    )
    .is_err());
}

/// A LIMIT after a COLLECT caps the groups. It used to be pushed into the
/// scan, which then grouped only the first documents (both paths had it).
#[test]
fn limit_after_collect_caps_groups_not_documents() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let all = same(&engine, "FOR d IN c COLLECT k = d.k RETURN k");
    let two = same(&engine, "FOR d IN c COLLECT k = d.k LIMIT 2 RETURN k");
    assert_eq!(two, all[..2].to_vec());
    let skip = same(&engine, "FOR d IN c COLLECT k = d.k LIMIT 3, 2 RETURN k");
    assert_eq!(skip, all[3..5].to_vec());
    assert_eq!(
        same(
            &engine,
            "FOR d IN c COLLECT WITH COUNT INTO n LIMIT 1 RETURN n"
        ),
        vec![json!(66)]
    );
    let query = parse("FOR d IN c COLLECT k = d.k LIMIT 2 RETURN k").unwrap();
    let explain = executor(&engine, false, &BindVars::new())
        .explain(&query)
        .unwrap();
    assert_eq!(explain.collections[0].access_type, "full_scan");
    assert_eq!(explain.documents_scanned, 66);
}

/// The loop folded into the COLLECT can sit inside another loop, or a
/// subquery run once per row.
#[test]
fn inner_loops_and_subqueries() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let binds = BindVars::new();
    for reuse in [true, false] {
        for q in [
            "FOR u IN users FOR d IN c FILTER d.k == u.k \
             COLLECT name = u.name AGGREGATE s = SUM(d.v), n = COUNT() RETURN {name, s, n}",
            "FOR u IN users LET s = (FOR d IN c FILTER d.k == u.k \
             COLLECT AGGREGATE t = SUM(d.v) RETURN t)[0] RETURN {u: u._key, s}",
            "RETURN (FOR d IN c COLLECT t = d.t WITH COUNT INTO n RETURN {t, n})",
        ] {
            let query = parse(q).unwrap();
            let on = executor(&engine, true, &binds)
                .with_reuse_within_query(reuse)
                .execute(&query)
                .unwrap();
            let off = executor(&engine, false, &binds)
                .with_reuse_within_query(reuse)
                .execute(&query)
                .unwrap();
            assert_eq!(on, off, "reuse {reuse}: {q}");
        }
    }
}

/// A collection without a database context (the legacy storage API).
#[test]
fn without_a_database_context() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_collection("sales".to_string(), None).unwrap();
    engine
        .get_collection("sales")
        .unwrap()
        .insert_batch(mixed_docs())
        .unwrap();
    let q = "FOR d IN sales COLLECT k = d.k AGGREGATE s = SUM(d.v), n = COUNT() RETURN {k, s, n}";
    let query = parse(q).unwrap();
    let on = QueryExecutor::new(&engine).execute(&query).unwrap();
    let off = QueryExecutor::new(&engine)
        .with_streaming_collect(false)
        .execute(&query)
        .unwrap();
    assert_eq!(on, off);
    let explain = QueryExecutor::new(&engine).explain(&query).unwrap();
    assert!(explain.warnings.iter().any(|w| w.contains(FOLDED)));
}

#[test]
fn explain_reports_the_fold() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let binds = BindVars::new();
    let q = "FOR d IN c FILTER d.t == 'red' COLLECT k = d.k AGGREGATE s = SUM(d.v) RETURN {k, s}";
    let query = parse(q).unwrap();
    let groups = run(&engine, q, true, &binds).unwrap();

    let ex = executor(&engine, true, &binds);
    let explain = ex.explain(&query).unwrap();
    assert_eq!(explain.collections[0].access_type, "full_scan");
    let note = explain
        .warnings
        .iter()
        .find(|w| w.contains(FOLDED))
        .unwrap_or_else(|| panic!("{:?}", explain.warnings));
    assert!(
        note.contains("'c'") && note.contains("reading only k, t, v from the stored bytes"),
        "{note}"
    );
    // Without the typed reads, the fields are decoded.
    let generic = executor(&engine, true, &binds)
        .with_typed_collect(false)
        .explain(&query)
        .unwrap();
    assert!(
        generic
            .warnings
            .iter()
            .any(|w| w.contains(FOLDED) && w.contains("decoding only k, t, v")),
        "{:?}",
        generic.warnings
    );
    assert_eq!(explain.documents_scanned, 66);
    assert_eq!(explain.documents_returned, groups.len());
    assert_eq!(explain.filters.len(), 1);
    assert_eq!(explain.filters[0].documents_before, 66);
    assert_eq!(explain.filters[0].documents_after, 33);

    // Turned off, EXPLAIN shows the materialising scan, and the COLLECT
    // that follows it: the rows returned are the groups either way.
    let off = executor(&engine, false, &binds).explain(&query).unwrap();
    assert!(!off.warnings.iter().any(|w| w.contains(FOLDED)));
    assert_eq!(off.documents_returned, groups.len());

    // Without running it.
    let plan = ex.explain_plan(&query).unwrap();
    assert!(
        plan.warnings.iter().any(|w| w.contains(FOLDED)),
        "{:?}",
        plan.warnings
    );

    // One collection read.
    let ex = executor(&engine, true, &binds);
    ex.execute(&query).unwrap();
    assert_eq!(ex.collection_scans(), 1);

    // Whole documents when the clauses need them.
    let whole = parse("FOR d IN c COLLECT t = d.t INTO g RETURN {t, g}").unwrap();
    let explain = executor(&engine, true, &binds).explain(&whole).unwrap();
    assert!(
        explain
            .warnings
            .iter()
            .any(|w| w.contains(FOLDED) && w.contains("whole documents")),
        "{:?}",
        explain.warnings
    );
}

/// Shapes that keep the materialising path: same answer, nothing folded.
#[test]
fn shapes_left_to_the_materialising_path() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let binds = BindVars::new();
    let db = engine.get_database(DB).unwrap();
    db.get_collection("c")
        .unwrap()
        .create_index(
            "idx_t".to_string(),
            vec!["t".to_string()],
            solidb::IndexType::Persistent,
            false,
        )
        .unwrap();
    for q in [
        // Served by an index.
        "FOR d IN c FILTER d.t == 'red' COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}",
        // Not a collection, or not a plain FOR / FILTER / LET body.
        "FOR x IN 1..50 COLLECT m = x % 3 WITH COUNT INTO n RETURN {m, n}",
        "LET c = [1, 2, 2] FOR x IN c COLLECT v = x WITH COUNT INTO n RETURN {v, n}",
        "FOR d IN c FOR e IN d.nested.list COLLECT m = e % 2 WITH COUNT INTO n RETURN {m, n}",
        "FOR d IN c SEARCH d.t == 'red' COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}",
    ] {
        let on = run(&engine, q, true, &binds);
        let off = run(&engine, q, false, &binds);
        assert_eq!(on, off, "{q}");
        assert!(on.is_ok(), "{q}: {on:?}");
        assert!(!folded(&engine, q, &binds), "folded: {q}");
    }
}

/// A row policy is applied to each document before it is grouped, as the
/// scan applies it.
#[test]
fn row_policy_is_applied_per_document() {
    const TENANTS: [&str; 2] = ["acme", "other"];
    const STATUSES: [&str; 3] = ["a", "b", "c"];
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine
        .create_collection("orders".to_string(), None)
        .unwrap();
    engine
        .get_collection("orders")
        .unwrap()
        .insert_batch(
            (0..40)
                .map(|i| json!({"tenant": TENANTS[i % 2], "status": STATUSES[i % 3], "n": i}))
                .collect(),
        )
        .unwrap();
    let admin = QueryPrincipal::from_roles("root", vec!["admin".to_string()]);
    let viewer = QueryPrincipal {
        user: "ada".into(),
        roles: vec!["viewer".into()],
        can_read: true,
        can_write: false,
        can_admin: false,
        admin_of_database: false,
    };
    QueryExecutor::new(&engine)
        .with_principal(admin)
        .execute(&parse(r#"RETURN ROW_POLICY("orders", "doc.tenant == \"acme\"")"#).unwrap())
        .unwrap();
    let q =
        "FOR o IN orders COLLECT s = o.status AGGREGATE n = COUNT(), t = SUM(o.n) RETURN {s, n, t}";
    let query = parse(q).unwrap();
    let run_as = |stream: bool| {
        QueryExecutor::new(&engine)
            .with_principal(viewer.clone())
            .with_streaming_collect(stream)
            .execute(&query)
            .unwrap()
    };
    let on = run_as(true);
    assert_eq!(on, run_as(false));
    let total: i64 = on.iter().map(|g| g["n"].as_i64().unwrap()).sum();
    assert_eq!(total, 20, "only acme's rows: {on:?}");
    for (sql, expected) in [
        (
            "FOR o IN orders COLLECT AGGREGATE totals=SUM_BY_KEY(o.tenant,o.n) RETURN totals",
            json!([{"key":"acme","amount":380}]),
        ),
        (
            "FOR o IN orders COLLECT k=o.n AGGREGATE t=SUM(o.n) SORT t DESC,k ASC LIMIT 1 RETURN k",
            json!(38),
        ),
    ] {
        let rows = QueryExecutor::new(&engine)
            .with_principal(viewer.clone())
            .execute(&parse(sql).unwrap())
            .unwrap();
        assert_eq!(rows, [expected]);
    }
    let explain = QueryExecutor::new(&engine)
        .with_principal(viewer.clone())
        .explain(&query)
        .unwrap();
    assert!(
        explain
            .warnings
            .iter()
            .any(|w| w.contains(FOLDED) && w.contains("whole documents")),
        "{:?}",
        explain.warnings
    );
}

/// A columnar collection and a search view read other storage: left to the
/// materialising path, which reads them.
#[test]
fn columnar_and_search_views_are_left_alone() {
    use solidb::storage::columnar::{ColumnDef, ColumnType, ColumnarCollection, CompressionType};
    let (engine, _tmp) = engine_with(mixed_docs());
    let database = engine.get_database(DB).unwrap();
    let db_arc = database.db_arc();
    let cf_name = format!("{DB}:_columnar_metrics");
    if db_arc.cf_handle(&cf_name).is_none() {
        db_arc.create_cf(&cf_name).unwrap();
    }
    let column = |name: &str, data_type| ColumnDef {
        name: name.to_string(),
        data_type,
        nullable: false,
        indexed: false,
        index_type: None,
    };
    ColumnarCollection::new(
        "metrics".to_string(),
        DB,
        db_arc,
        vec![
            column("host", ColumnType::String),
            column("value", ColumnType::Float64),
        ],
        CompressionType::Lz4,
    )
    .unwrap()
    .insert_rows(vec![
        json!({"host": "a", "value": 10.0}),
        json!({"host": "b", "value": 20.0}),
        json!({"host": "a", "value": 30.0}),
    ])
    .unwrap();
    let binds = BindVars::new();
    let q = "FOR m IN metrics COLLECT h = m.host AGGREGATE s = SUM(m.value) RETURN {h, s}";
    let on = run(&engine, q, true, &binds).unwrap();
    assert_eq!(on, run(&engine, q, false, &binds).unwrap());
    assert_eq!(
        on,
        vec![json!({"h": "a", "s": 40.0}), json!({"h": "b", "s": 20.0})]
    );
    assert!(!folded(&engine, q, &binds));

    let editor = QueryPrincipal::from_roles("tester", vec!["editor".to_string()]);
    QueryExecutor::with_database(&engine, DB.to_string())
        .with_principal(editor)
        .execute(&parse(r#"RETURN CREATE_VIEW("people", {collection: "users"})"#).unwrap())
        .unwrap();
    let q = "FOR p IN people COLLECT k = p.k WITH COUNT INTO n RETURN {k, n}";
    let on = run(&engine, q, true, &binds).unwrap();
    assert_eq!(on, run(&engine, q, false, &binds).unwrap());
    assert_eq!(on.len(), 4, "{on:?}");
    assert!(!folded(&engine, q, &binds));
}

/// A sharded collection is read from its shards (scatter-gather), never
/// from the local collection, which holds none of its documents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sharded_collections_are_read_from_their_shards() {
    use solidb::sharding::coordinator::{CollectionShardConfig, ShardCoordinator};
    use std::sync::Arc;
    let tmp = TempDir::new().unwrap();
    let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("s".to_string(), None).unwrap();
    let config = CollectionShardConfig {
        num_shards: 3,
        shard_key: "_key".to_string(),
        replication_factor: 1,
        zones: None,
    };
    db.get_collection("s")
        .unwrap()
        .set_shard_config(&config)
        .unwrap();
    let coord = Arc::new(ShardCoordinator::new(engine.clone(), None, None));
    coord.init_collection("d", "s", &config).unwrap();
    coord.create_shards("d", "s").await.unwrap();

    let run = |q: &'static str, stream: bool| {
        let (engine, coord) = (engine.clone(), coord.clone());
        tokio::task::spawn_blocking(move || {
            QueryExecutor::with_database(&engine, "d".to_string())
                .with_shard_coordinator(coord)
                .with_streaming_collect(stream)
                .execute(&parse(q).unwrap())
                .map_err(|e| e.to_string())
        })
    };
    run(
        r#"FOR i IN 1..12 INSERT {_key: CONCAT("k", i), n: i, tag: i % 2 == 0 ? "even" : "odd"} INTO s"#,
        true,
    )
    .await
    .unwrap()
    .unwrap();
    let q = "FOR d IN s COLLECT tag = d.tag AGGREGATE total = SUM(d.n), n = COUNT() RETURN {tag, total, n}";
    let on = run(q, true).await.unwrap().unwrap();
    let off = run(q, false).await.unwrap().unwrap();
    assert_eq!(on, off);
    assert_eq!(
        on,
        vec![
            json!({"tag": "even", "total": 42, "n": 6}),
            json!({"tag": "odd", "total": 36, "n": 6}),
        ]
    );
}

/// The memory regression: with the row ceiling at 10,000 over 100,000
/// documents, the streaming COLLECT answers, because it never holds more
/// than its groups; the materialising path reads the collection into rows
/// first and is stopped by the ceiling. What a COLLECT does keep — `INTO`
/// members, one row per group — is still bounded by it.
#[test]
fn streaming_collect_holds_groups_not_documents() {
    const DOCS: usize = 100_000;
    const CEILING: usize = 10_000;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("orders".to_string(), None).unwrap();
    let orders = db.get_collection("orders").unwrap();
    let statuses = ["new", "paid", "shipped", "done", "void"];
    for start in (0..DOCS).step_by(10_000) {
        let batch = (start..start + 10_000)
            .map(|i| json!({"status": statuses[i % 5], "amount": (i % 100) as f64 + 0.5, "n": i}))
            .collect();
        orders.insert_batch(batch).unwrap();
    }
    let run = |q: &str, stream: bool| {
        QueryExecutor::with_database(&engine, DB.to_string())
            .with_max_intermediate_rows(CEILING)
            .with_streaming_collect(stream)
            .execute(&parse(q).unwrap())
            .map_err(|e| e.to_string())
    };
    let over_ceiling = |r: Result<Vec<Value>, String>, q: &str| {
        let err = r.expect_err(q);
        assert!(err.contains("intermediate row limit"), "{q}: {err}");
    };

    let q = "FOR o IN orders COLLECT status = o.status \
             AGGREGATE n = COUNT(), total = SUM(o.amount) RETURN {status, n, total}";
    let groups = run(q, true).unwrap();
    assert_eq!(groups.len(), 5);
    for g in &groups {
        assert_eq!(g["n"], json!(DOCS / 5), "{g}");
    }
    let total: f64 = groups.iter().map(|g| g["total"].as_f64().unwrap()).sum();
    assert_eq!(
        total,
        (0..DOCS).map(|i| (i % 100) as f64 + 0.5).sum::<f64>()
    );
    over_ceiling(run(q, false), q);

    let q = "FOR o IN orders FILTER o.amount > 50 COLLECT WITH COUNT INTO n RETURN n";
    assert_eq!(run(q, true).unwrap(), vec![json!(DOCS / 2)]);
    over_ceiling(run(q, false), q);

    let q = "FOR o IN orders COLLECT WITH COUNT INTO n RETURN n";
    assert_eq!(run(q, true).unwrap(), vec![json!(DOCS)]);
    over_ceiling(run(q, false), q);

    // What the COLLECT keeps is still bounded.
    let q = "FOR o IN orders COLLECT s = o.status INTO keys = o._key RETURN LENGTH(keys)";
    over_ceiling(run(q, true), q);
    let q = "FOR o IN orders COLLECT n = o.n RETURN n";
    over_ceiling(run(q, true), q);
    // A list keeps values, one to a row; a median or a percentile keeps
    // numbers, eight to a row.
    let q = "FOR o IN orders FILTER o.n < 60000 COLLECT AGGREGATE l = COLLECT_LIST(o.amount) RETURN LENGTH(l)";
    over_ceiling(run(q, true), q);
    let q = "FOR o IN orders FILTER o.n < 60000 COLLECT AGGREGATE m = MEDIAN(o.amount) RETURN m";
    assert_eq!(run(q, true).unwrap(), vec![json!(50.0)]);
    let q = "FOR o IN orders COLLECT AGGREGATE m = MEDIAN(o.amount) RETURN m";
    over_ceiling(run(q, true), q);
    // Several of one argument keep its numbers once.
    let q = "FOR o IN orders FILTER o.n < 60000 COLLECT AGGREGATE a = PERCENTILE(o.amount, 50), \
             b = PERCENTILE(o.amount, 95), c = PERCENTILE(o.amount, 99), m = MEDIAN(o.amount) \
             RETURN [a, b, c, m]";
    assert_eq!(run(q, true).unwrap(), vec![json!([49.5, 94.5, 98.5, 50.0])]);
}

// ---------------------------------------------------------------------------
// Typed reads and parallel scans (#776)
// ---------------------------------------------------------------------------

/// How a streamed COLLECT is run: typed reads or decoded documents, and
/// with how many threads (`(threads, min_docs_per_thread)`).
#[derive(Clone, Copy, Debug)]
struct Mode {
    typed: bool,
    threads: usize,
    min_docs: usize,
}

const GENERIC: Mode = Mode {
    typed: false,
    threads: 1,
    min_docs: 1,
};
const TYPED: Mode = Mode {
    typed: true,
    threads: 1,
    min_docs: 1,
};
/// Four threads for any collection of eight documents or more.
const PARALLEL: Mode = Mode {
    typed: true,
    threads: 4,
    min_docs: 2,
};

fn executor_in<'a>(engine: &'a StorageEngine, mode: Mode, binds: &BindVars) -> QueryExecutor<'a> {
    executor(engine, true, binds)
        .with_typed_collect(mode.typed)
        .with_scan_threads(mode.threads, mode.min_docs)
}

fn run_in(
    engine: &StorageEngine,
    q: &str,
    mode: Mode,
    binds: &BindVars,
) -> Result<Vec<Value>, String> {
    let query = parse(q).unwrap_or_else(|e| panic!("parse {q}: {e}"));
    executor_in(engine, mode, binds)
        .execute(&query)
        .map_err(|e| e.to_string())
}

/// The note EXPLAIN gives about the fold, run (`analyze`) and planned.
fn notes(engine: &StorageEngine, q: &str, mode: Mode, binds: &BindVars) -> (String, String) {
    let query = parse(q).unwrap();
    let ex = executor_in(engine, mode, binds);
    let find = |warnings: Vec<String>| {
        warnings
            .into_iter()
            .find(|w| w.contains(FOLDED))
            .unwrap_or_else(|| panic!("not folded: {q}"))
    };
    (
        find(ex.explain(&query).unwrap().warnings),
        find(ex.explain_plan(&query).unwrap().warnings),
    )
}

/// The answer of every way to run `q` — materialised, streamed with decoded
/// documents, streamed with typed reads on one thread and on four — after
/// checking they are all the same, errors included.
fn same_everywhere(
    engine: &StorageEngine,
    q: &str,
    binds: &BindVars,
) -> Result<Vec<Value>, String> {
    let materialised = run(engine, q, false, binds);
    for mode in [GENERIC, TYPED, PARALLEL] {
        assert_eq!(
            run_in(engine, q, mode, binds),
            materialised,
            "{q} in {mode:?}"
        );
    }
    materialised
}

#[test]
fn typed_reads_agree_with_decoded_documents() {
    let (engine, _tmp) = engine_with(mixed_docs());
    let mut binds = BindVars::new();
    binds.insert("min".to_string(), json!(2));
    binds.insert("tag".to_string(), json!("blue"));
    binds.insert("set".to_string(), json!([1, "a", null, [1, 2]]));
    let mergeable = "n = COUNT(), cn = COUNT(d.v), len = LENGTH(d.v), s = SUM(d.v), \
         a = AVG(d.v), mn = MIN(d.v), mx = MAX(d.v), cd = COUNT_DISTINCT(d.v), \
         ba = BIT_AND(d.i), bo = BIT_OR(d.i), bx = BIT_XOR(d.i), mi = MIN(d.i), mxs = MAX(d.t)";
    let ordered = "u = UNIQUE(d.v), su = SORTED_UNIQUE(d.v), l = COLLECT_LIST(d.v), \
         var = VARIANCE(d.v), sd = STDDEV_SAMPLE(d.v), med = MEDIAN(d.v)";
    let typed = [
        "FOR d IN c COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c COLLECT k = d.k, t = d.t RETURN [k, t]".to_string(),
        "FOR d IN c COLLECT WITH COUNT INTO n RETURN n".to_string(),
        format!("FOR d IN c COLLECT k = d.k AGGREGATE {mergeable} RETURN MERGE({{k}}, {{n, cn, len, s, a, mn, mx, cd, ba, bo, bx, mi, mxs}})"),
        format!("FOR d IN c COLLECT AGGREGATE {mergeable} RETURN {{n, cn, len, s, a, mn, mx, cd, ba, bo, bx, mi, mxs}}"),
        format!("FOR d IN c COLLECT t = d.t AGGREGATE {ordered} RETURN {{t, u, su, l, var, sd, med}}"),
        "FOR d IN c COLLECT k = d.nested.deep AGGREGATE s = SUM(d.nested.deep) RETURN {k, s}".to_string(),
        "FOR d IN c COLLECT k = d.v.a, m = d.v.missing WITH COUNT INTO n RETURN {k, m, n}".to_string(),
        "FOR d IN c COLLECT k = d.nested.list WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.t == 'red' COLLECT k = d.k AGGREGATE s = SUM(d.v) RETURN {k, s}".to_string(),
        "FOR d IN c FILTER d.v != null FILTER d.v > 2 COLLECT WITH COUNT INTO n RETURN n".to_string(),
        "FOR d IN c FILTER 2 < d.v COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.v <= 'x' AND d.v >= -3 COLLECT WITH COUNT INTO n RETURN n".to_string(),
        "FOR d IN c FILTER d.v >= @min AND d.t == @tag COLLECT k = d.k AGGREGATE s = SUM(d.v) RETURN {k, s}".to_string(),
        "FOR d IN c FILTER d.k IN [1, 'a', null] COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.k NOT IN @set COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.t IN {red: 1} COLLECT WITH COUNT INTO n RETURN n".to_string(),
        "FOR d IN c FILTER NOT (d.v < 3) OR d.t == 'blue' COLLECT t = d.t WITH COUNT INTO n RETURN {t, n}".to_string(),
        "FOR d IN c FILTER d.v COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.nested.deep FILTER d.missing == null COLLECT WITH COUNT INTO n RETURN n".to_string(),
        "FOR d IN c FILTER d.k == [1.0, 2] OR d.k == {x: 1} COLLECT k = d.k WITH COUNT INTO n RETURN {k, n}".to_string(),
        "FOR d IN c FILTER d.v > 1000000000 COLLECT AGGREGATE s = SUM(d.v) RETURN s".to_string(),
    ];
    for q in &typed {
        same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
        let (run_note, plan_note) = notes(&engine, q, TYPED, &binds);
        assert!(
            run_note.contains("from the stored bytes"),
            "{q}: {run_note}"
        );
        assert_eq!(run_note, plan_note, "{q}");
    }

    // Not compiled: decoded documents, the same answer.
    for q in [
        "FOR d IN c FILTER IS_NUMBER(d.v) COLLECT k = d.k AGGREGATE s = SUM(d.v) RETURN {k, s}",
        "FOR d IN c COLLECT k = d._key RETURN k",
        "FOR d IN c COLLECT x = d[\"a.b\"] WITH COUNT INTO n RETURN {x, n}",
        "FOR d IN c LET y = d.v COLLECT k = y WITH COUNT INTO n RETURN {k, n}",
        "FOR d IN c COLLECT k = d.k INTO g = d.t RETURN {k, g}",
        "FOR d IN c FILTER d.v == d.i COLLECT WITH COUNT INTO n RETURN n",
    ] {
        same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
        let (run_note, _) = notes(&engine, q, TYPED, &binds);
        assert!(
            !run_note.contains("from the stored bytes"),
            "{q}: {run_note}"
        );
    }
}

const STATUSES3: [&str; 3] = ["new", "paid", "shipped"];

/// `orders`-like documents where the order of addition shows in a float sum,
/// where `1` and `1.0` (and `2` and `2.0` as extremes) are first met in the
/// first key range, and where a group exists only in the last.
fn tricky_docs(count: usize) -> Vec<Value> {
    let amounts = [1e16, 0.1, -1e16, 3.3, 1e-7, 2.5, -0.3];
    (0..count)
        .map(|i| {
            // The first rows of group 1 carry 1.0, later ones 1; in group
            // 0 the least `x` is 2.0 in the first rows, an equal 2 later.
            let g = match i % 7 {
                1 if i < count / 8 => json!(1.0),
                g => json!(g),
            };
            let x = if i % 7 == 0 && i < count / 8 {
                json!(2.0)
            } else if i % 11 == 0 {
                json!(2)
            } else {
                json!(i % 50 + 3)
            };
            let mut doc = json!({
                "_key": format!("k{i:05}"),
                "g": g,
                "x": x,
                "amount": amounts[i % amounts.len()] * (1.0 + (i % 13) as f64),
                "status": STATUSES3[i % 3],
                "flags": i as i64 & 0xff,
                "items": [{"sku": format!("S{}", i % 17), "qty": i % 4}],
            });
            if i >= count - count / 10 {
                doc["status"] = json!("late");
            }
            doc
        })
        .collect()
}

#[test]
fn parallel_scans_give_the_sequential_answer() {
    let (engine, _tmp) = engine_with(tricky_docs(3_000));
    let binds = BindVars::new();
    let coll = engine
        .get_database(DB)
        .unwrap()
        .get_collection("c")
        .unwrap();
    for q in [
        "FOR d IN c COLLECT g = d.g AGGREGATE n = COUNT(), s = SUM(d.amount), a = AVG(d.amount), \
         mn = MIN(d.x), mx = MAX(d.x), cd = COUNT_DISTINCT(d.status), bo = BIT_OR(d.flags), \
         bx = BIT_XOR(d.flags) RETURN {g, n, s, a, mn, mx, cd, bo, bx}",
        "FOR d IN c COLLECT status = d.status AGGREGATE n = COUNT(), total = SUM(d.amount) \
         RETURN {status, n, total}",
        "FOR d IN c FILTER d.amount > 0 COLLECT status = d.status AGGREGATE n = COUNT(), \
         total = SUM(d.amount) RETURN {status, n, total}",
        "FOR d IN c COLLECT WITH COUNT INTO n RETURN n",
        "FOR d IN c COLLECT AGGREGATE s = SUM(d.amount), mn = MIN(d.g) RETURN {s, mn}",
        "FOR d IN c FILTER d.status == 'late' COLLECT g = d.g WITH COUNT INTO n RETURN {g, n}",
        "FOR d IN c FILTER d.status == 'nobody' COLLECT g = d.g WITH COUNT INTO n RETURN {g, n}",
        "FOR d IN c FILTER d.status == 'nobody' COLLECT AGGREGATE s = SUM(d.amount) RETURN s",
        // Exact sums of the values and of their squares; the numbers,
        // selected whatever their order; a sketch.
        "FOR d IN c COLLECT g = d.g AGGREGATE sd = STDDEV(d.amount), v = VARIANCE_SAMPLE(d.amount), \
         m = MEDIAN(d.amount), p = PERCENTILE(d.amount, 90), \
         q = PERCENTILE(d.amount, 12.5, 'interpolation'), ad = APPROX_COUNT_DISTINCT(d.x) \
         RETURN {g, sd, v, m, p, q, ad}",
        "FOR d IN c COLLECT AGGREGATE sd = STDDEV_SAMPLE(d.amount), m = MEDIAN(d.x), \
         ad = APPROX_COUNT_DISTINCT(d.amount) RETURN {sd, m, ad}",
    ] {
        let groups = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
        assert!(!groups.is_empty() || q.contains("nobody"), "{q}");
    }

    // The group key and the extreme are the first row's: 1.0 and 2.0.
    let first = run_in(
        &engine,
        "FOR d IN c COLLECT g = d.g AGGREGATE mn = MIN(d.x) RETURN {g, mn}",
        PARALLEL,
        &binds,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&first[1]["g"]).unwrap(),
        "1.0",
        "{first:?}"
    );
    assert_eq!(
        serde_json::to_string(&first[0]["mn"]).unwrap(),
        "2.0",
        "{first:?}"
    );

    // The run was split where the engine can read ranges at one snapshot.
    let q = "FOR d IN c COLLECT status = d.status AGGREGATE n = COUNT() RETURN {status, n}";
    let parallel = |note: &str| note.contains("key ranges read in parallel");
    let (mut run_note, plan_note) = notes(&engine, q, PARALLEL, &binds);
    if coll.supports_parallel_scan() {
        // Other tests may hold the process's scan threads for a moment.
        for _ in 0..20 {
            if parallel(&run_note) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            run_note = notes(&engine, q, PARALLEL, &binds).0;
        }
        assert!(parallel(&run_note), "{run_note}");
        assert_eq!(run_note, plan_note);
    } else {
        assert!(!parallel(&run_note) && !parallel(&plan_note), "{run_note}");
    }
    // Aggregates whose partial results do not merge exactly stay on one
    // thread.
    let (note, plan) = notes(
        &engine,
        "FOR d IN c COLLECT s = d.status AGGREGATE l = COLLECT_LIST(d.g) RETURN {s, l}",
        PARALLEL,
        &binds,
    );
    assert!(!parallel(&note) && !parallel(&plan), "{note}");
    // One thread asked for, one used.
    let (note, _) = notes(&engine, q, TYPED, &binds);
    assert!(!parallel(&note), "{note}");
}

/// `PERCENTILE(expr, p[, method])` and `APPROX_COUNT_DISTINCT(expr)` as
/// aggregates answer what the functions of those names answer over the
/// group's values.
#[test]
fn aggregates_that_are_also_array_functions() {
    let (engine, _tmp) = engine_with(tricky_docs(500));
    let pairs = [
        ("PERCENTILE(d.amount, 95)", "PERCENTILE(g, 95)"),
        ("PERCENTILE(d.amount, 0)", "PERCENTILE(g, 0)"),
        ("QUANTILE(d.amount, 100)", "PERCENTILE(g, 100)"),
        (
            "PERCENTILE(d.amount, 33.3, 'interpolation')",
            "PERCENTILE(g, 33.3, 'interpolation')",
        ),
        ("PERCENTILE(d.amount, 150)", "PERCENTILE(g, 150)"),
        ("PERCENTILE(d.amount, 'high')", "PERCENTILE(g, 'high')"),
        (
            "APPROX_COUNT_DISTINCT(d.amount)",
            "APPROX_COUNT_DISTINCT(g)",
        ),
        ("MEDIAN(d.amount)", "MEDIAN(g)"),
        ("STDDEV(d.amount)", "STDDEV(g)"),
        ("VARIANCE_SAMPLE(d.amount)", "VARIANCE_SAMPLE(g)"),
    ];
    for (aggregate, function) in pairs {
        let one = same(
            &engine,
            &format!("FOR d IN c COLLECT s = d.status AGGREGATE r = {aggregate} RETURN [s, r]"),
        );
        let other = same(
            &engine,
            &format!("FOR d IN c COLLECT s = d.status INTO g = d.amount RETURN [s, {function}]"),
        );
        assert!(!one.is_empty());
        assert_eq!(one, other, "{aggregate}");
    }
    // A value that is not a number is not among a percentile's; null is
    // among the distinct values. (Rows in memory: no scan to fold into.)
    assert_eq!(
        run(
            &engine,
            "FOR d IN [{v: 1}, {v: 'x'}, {v: null}, {v: 3}, {v: 1.0}, {}] COLLECT AGGREGATE \
             p = PERCENTILE(d.v, 100), n = APPROX_COUNT_DISTINCT(d.v) RETURN [p, n]",
            true,
            &BindVars::new()
        )
        .unwrap(),
        vec![json!([3.0, 4.0])]
    );
    // Several of one argument, which keep its numbers once, answer what
    // each answers alone.
    let together = same(
        &engine,
        "FOR d IN c COLLECT s = d.status AGGREGATE a = PERCENTILE(d.amount, 50), \
         b = PERCENTILE(d.amount, 95, 'interpolation'), m = MEDIAN(d.amount), x = PERCENTILE(d.x, 95), \
         y = MEDIAN(d.x), z = PERCENTILE(d.amount, 150) RETURN [a, b, m, x, y, z]",
    );
    let alone: Vec<Vec<Value>> = [
        "PERCENTILE(d.amount, 50)",
        "PERCENTILE(d.amount, 95, 'interpolation')",
        "MEDIAN(d.amount)",
        "PERCENTILE(d.x, 95)",
        "MEDIAN(d.x)",
        "PERCENTILE(d.amount, 150)",
    ]
    .iter()
    .map(|aggregate| {
        same(
            &engine,
            &format!("FOR d IN c COLLECT s = d.status AGGREGATE r = {aggregate} RETURN r"),
        )
    })
    .collect();
    for (group, row) in together.iter().enumerate() {
        let each: Vec<Value> = alone.iter().map(|column| column[group].clone()).collect();
        assert_eq!(row, &Value::Array(each), "group {group}");
    }
    // No row at all.
    assert_eq!(
        same(
            &engine,
            "FOR d IN c FILTER false COLLECT AGGREGATE p = PERCENTILE(d.amount, 50), \
             n = APPROX_COUNT_DISTINCT(d.amount) RETURN [p, n]"
        ),
        vec![json!([null, 0.0])]
    );
    // The rank as a bind variable.
    let mut binds = BindVars::new();
    binds.insert("p".to_string(), json!(95));
    assert_eq!(
        same_with(
            &engine,
            "FOR d IN c COLLECT AGGREGATE r = PERCENTILE(d.amount, @p) RETURN r",
            &binds
        )
        .unwrap(),
        same(
            &engine,
            "FOR d IN c COLLECT AGGREGATE r = PERCENTILE(d.amount, 95) RETURN r"
        )
    );
    // What follows the argument is a constant, and only where one is read.
    for (q, why) in [
        (
            "FOR d IN c COLLECT AGGREGATE r = PERCENTILE(d.amount, d.x) RETURN r",
            "a constant or a bind variable",
        ),
        (
            "FOR d IN c COLLECT AGGREGATE r = SUM(d.amount, 2) RETURN r",
            "takes one argument",
        ),
        (
            "FOR d IN c COLLECT AGGREGATE r = PERCENTILE(d.amount, 1, 'rank', 2) RETURN r",
            "optionally a method",
        ),
    ] {
        let error = parse(q).unwrap_err().to_string();
        assert!(error.contains(why), "{q}: {error}");
    }
}

/// Sums whose value depends on the order of addition give one answer: the
/// correctly rounded sum, whatever the split.
#[test]
fn float_sums_do_not_depend_on_the_split() {
    let values = [1e16, 1.0, -1e16, 0.1, 0.2, 0.3, 1e-9, 3.3, -2.2];
    let docs: Vec<Value> = (0..900)
        .map(|i| json!({"_key": format!("f{i:04}"), "v": values[i % values.len()], "g": i % 2}))
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let q = "FOR d IN c COLLECT g = d.g AGGREGATE s = SUM(d.v), a = AVG(d.v) RETURN {g, s, a}";
    let expected = same_everywhere(&engine, q, &binds).unwrap();
    for (threads, min_docs) in [(2, 2), (3, 2), (7, 2), (16, 2)] {
        let mode = Mode {
            typed: true,
            threads,
            min_docs,
        };
        assert_eq!(
            run_in(&engine, q, mode, &binds).unwrap(),
            expected,
            "{threads}"
        );
    }
    // The array builtins add the same way. Integers, and no number at all,
    // add to an integer; a float zero keeps its sign.
    let ret = |q: &str| serde_json::to_string(&run(&engine, q, true, &binds).unwrap()).unwrap();
    assert_eq!(
        ret("RETURN SUM([0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1])"),
        "[1.0]"
    );
    assert_eq!(ret("RETURN AVG([0.1, 0.2, 0.3])"), "[0.19999999999999998]");
    assert_eq!(
        ret("RETURN [SUM([]), SUM([-0.0]), SUM([1, -1]), SUM(['x'])]"),
        "[[0,-0.0,0,0]]"
    );

    // 100 repetitions of the nine values per group: exactly 100 times their
    // sum, which a running f64 sum misses.
    let per_cycle: f64 = 1.0 + 0.1 + 0.2 + 0.3 + 1e-9 + 3.3 - 2.2;
    let total: f64 = expected.iter().map(|g| g["s"].as_f64().unwrap()).sum();
    assert!((total - 100.0 * per_cycle).abs() < 1e-9, "{expected:?}");
}

/// The key ranges a scan is split into cover every document once, in
/// order, whatever their number and however the keys are spread.
#[test]
fn key_ranges_cover_every_document_once() {
    let mut key_sets: Vec<Vec<String>> = vec![
        vec![],
        vec!["only".to_string()],
        vec!["a".to_string(), "b".to_string()],
        (0..1000).map(|i| format!("{i:06}")).collect(),
    ];
    // Skewed: many keys under one prefix, a few far away.
    let mut skewed: Vec<String> = (0..500).map(|i| format!("aaa{i:04}")).collect();
    skewed.extend((0..5).map(|i| format!("zz{i}")));
    key_sets.push(skewed);
    // Keys that are prefixes of one another.
    key_sets.push(vec![
        "x".into(),
        "xx".into(),
        "xxx".into(),
        "xxxx".into(),
        "y".into(),
    ]);
    for keys in key_sets {
        let docs: Vec<Value> = keys.iter().map(|k| json!({"_key": k, "v": 1})).collect();
        let (engine, _tmp) = engine_with(docs);
        let coll = engine
            .get_database(DB)
            .unwrap()
            .get_collection("c")
            .unwrap();
        for n in [1usize, 2, 3, 4, 8, 16, 64] {
            let ranges = coll.doc_partitions(n);
            assert!(!ranges.is_empty() && ranges.len() <= n, "{n}: {ranges:?}");
            assert_eq!(ranges[0].0, b"doc:".to_vec());
            assert_eq!(ranges.last().unwrap().1, b"doc;".to_vec());
            for pair in ranges.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "ranges must touch");
                assert!(pair[0].0 < pair[0].1, "empty range {pair:?}");
            }
            let snapshot = coll.scan_snapshot();
            let mut seen = Vec::new();
            for (lo, hi) in &ranges {
                coll.for_each_doc_bytes_in(lo, hi, snapshot.as_ref(), |bytes| {
                    let doc = solidb::storage::serializer::deserialize_doc_as_value(bytes).unwrap();
                    seen.push(doc["_key"].as_str().unwrap().to_string());
                    Ok(true)
                })
                .unwrap();
            }
            let mut expected = keys.clone();
            expected.sort();
            assert_eq!(seen, expected, "{n} ranges: {ranges:?}");
        }
    }
}

/// Key ranges cut where the engine says (solistore's split points, from its
/// memtables and then its table indexes), or from size estimates (RocksDB),
/// read at one snapshot: every document once, in order, before and after
/// the data is flushed, and a write made after the snapshot is not seen.
#[test]
fn engine_cut_ranges_read_one_snapshot() {
    let docs: Vec<Value> = (0..20_000)
        .map(|i| json!({"_key": format!("e{i:06}"), "s": STATUSES3[i % 3], "v": i}))
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let coll = engine
        .get_database(DB)
        .unwrap()
        .get_collection("c")
        .unwrap();
    assert!(coll.supports_parallel_scan());
    let read_all = |ranges: &[(Vec<u8>, Vec<u8>)],
                    snapshot: Option<&solidb::storage::kv::KvSnapshot<'_>>| {
        let mut keys = Vec::new();
        for (lo, hi) in ranges {
            coll.for_each_doc_bytes_in(lo, hi, snapshot, |bytes| {
                let doc = solidb::storage::serializer::deserialize_doc_as_value(bytes).unwrap();
                keys.push(doc["_key"].as_str().unwrap().to_string());
                Ok(true)
            })
            .unwrap();
        }
        keys
    };
    let expected: Vec<String> = (0..20_000).map(|i| format!("e{i:06}")).collect();
    for flushed in [false, true] {
        if flushed {
            engine.flush().unwrap();
        }
        let snapshot = coll.scan_snapshot().unwrap();
        let ranges = coll.doc_partitions_at(4, Some(&snapshot));
        assert!(ranges.len() >= 2, "flushed {flushed}: {ranges:?}");
        // Written after the snapshot: not in what it reads.
        coll.insert(json!({"_key": format!("late{flushed}"), "s": "z"}))
            .unwrap();
        assert_eq!(
            read_all(&ranges, Some(&snapshot)),
            expected,
            "flushed {flushed}"
        );
        drop(snapshot);
        coll.delete(&format!("late{flushed}")).unwrap();
    }
    let binds = BindVars::new();
    let q = "FOR d IN c COLLECT s = d.s AGGREGATE n = COUNT(), t = SUM(d.v) RETURN {s, n, t}";
    let groups = same_everywhere(&engine, q, &binds).unwrap();
    assert_eq!(groups.len(), 3, "{groups:?}");
    let parallel = |note: &str| note.contains("key ranges read in parallel");
    let (mut run_note, plan_note) = notes(&engine, q, PARALLEL, &binds);
    // Other tests may hold the process's scan threads for a moment.
    for _ in 0..20 {
        if parallel(&run_note) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        run_note = notes(&engine, q, PARALLEL, &binds).0;
    }
    assert!(parallel(&run_note), "{run_note}");
    assert_eq!(run_note, plan_note);
}

/// An empty collection and a one-document one, asked for many threads.
#[test]
fn tiny_collections_under_parallel_settings() {
    for docs in [vec![], vec![json!({"_key": "one", "s": "a", "v": 1.5})]] {
        let (engine, _tmp) = engine_with(docs);
        let binds = BindVars::new();
        let mode = Mode {
            typed: true,
            threads: 8,
            min_docs: 1,
        };
        for q in [
            "FOR d IN c COLLECT WITH COUNT INTO n RETURN n",
            "FOR d IN c COLLECT s = d.s AGGREGATE n = COUNT(), t = SUM(d.v) RETURN {s, n, t}",
            "FOR d IN c COLLECT AGGREGATE t = SUM(d.v), m = MAX(d.v) RETURN {t, m}",
        ] {
            let expected = run(&engine, q, false, &binds);
            assert_eq!(run_in(&engine, q, mode, &binds), expected, "{q}");
        }
    }
}

/// The row ceiling holds across the key ranges: folds that would hold more
/// than it between them fall back to the one-thread fold, which answers or
/// fails exactly as before.
#[test]
fn the_row_ceiling_holds_across_key_ranges() {
    let docs: Vec<Value> = (0..6_000)
        .map(|i| json!({"_key": format!("r{i:05}"), "n": i, "s": if i % 2 == 0 { "a" } else { "b" }}))
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let run_capped = |q: &str, mode: Mode| {
        executor_in(&engine, mode, &BindVars::new())
            .with_max_intermediate_rows(2_000)
            .execute(&parse(q).unwrap())
            .map_err(|e| e.to_string())
    };
    let many = "FOR d IN c COLLECT n = d.n RETURN n";
    for mode in [TYPED, PARALLEL] {
        let err = run_capped(many, mode).expect_err(many);
        assert!(err.contains("intermediate row limit"), "{err}");
    }
    let few = "FOR d IN c COLLECT s = d.s WITH COUNT INTO k RETURN {s, k}";
    assert_eq!(run_capped(few, PARALLEL), run_capped(few, TYPED));
    assert_eq!(
        run_capped(few, PARALLEL).unwrap(),
        vec![json!({"s": "a", "k": 3000}), json!({"s": "b", "k": 3000})]
    );
}

/// A FOR whose FILTERs a compound index serves, feeding a COLLECT, is folded
/// from the stored bytes of the documents the index names
/// (`try_index_collect`): the same answers as reading them as rows, on a
/// sparse index and on one that holds nulls, for one interval, several, an
/// IN list, and a FILTER the index only narrows.
#[test]
fn a_compound_index_read_is_folded_into_its_collect() {
    for sparse in [true, false] {
        let (engine, _tmp) = engine_with(mixed_docs());
        let coll = engine
            .get_database(DB)
            .unwrap()
            .get_collection("c")
            .unwrap();
        coll.create_index_with(
            "by_t_i".to_string(),
            vec!["t".to_string(), "i".to_string()],
            solidb::storage::IndexType::Persistent,
            false,
            sparse,
        )
        .unwrap();
        for (q, folded_here) in [
            (
                "FOR d IN c FILTER d.t == 'red' AND d.i >= 3 AND d.i < 12 \
                 COLLECT AGGREGATE n = COUNT(), s = SUM(d.i), m = MAX(d.v) RETURN [n, s, m]",
                true,
            ),
            (
                "FOR d IN c FILTER d.t IN ['red', 'blue'] AND d.i > 3 \
                 COLLECT k = d.k AGGREGATE n = COUNT(), a = AVG(d.i) RETURN [k, n, a]",
                true,
            ),
            (
                "FOR d IN c FILTER d.t == 'blue' AND d.i != 10 AND d.nested.deep == 1 \
                 COLLECT WITH COUNT INTO n RETURN n",
                true,
            ),
            (
                "FOR d IN c FILTER d.t == 'red' FILTER d.i <= 10 \
                 COLLECT i = d.i AGGREGATE lo = MIN(d.v), n = COUNT(d.k) RETURN [i, lo, n]",
                true,
            ),
            (
                "FOR d IN c FILTER d.t == 'nobody' AND d.i > 0 \
                 COLLECT AGGREGATE n = COUNT(), s = SUM(d.i) RETURN [n, s]",
                true,
            ),
            // An INTO keeps rows: the ordinary read.
            (
                "FOR d IN c FILTER d.t == 'red' AND d.i >= 3 COLLECT i = d.i INTO g = d._key \
                 RETURN [i, g]",
                false,
            ),
        ] {
            let binds = BindVars::new();
            let streamed = run(&engine, q, true, &binds);
            assert_eq!(
                streamed,
                run(&engine, q, false, &binds),
                "sparse={sparse} {q}"
            );
            assert!(!streamed.unwrap().is_empty(), "{q}");
            let said = executor(&engine, true, &binds)
                .explain(&parse(q).unwrap())
                .unwrap()
                .warnings
                .iter()
                .any(|w| w.contains("COLLECT folded into the index read"));
            assert_eq!(said, folded_here, "sparse={sparse} {q}");
        }
    }
}

// ---------------------------------------------------------------------------
// ARG_MIN / ARG_MAX, conditional aggregates, FIRST / LAST / ANY_VALUE,
// BOOL_AND / BOOL_OR and STRING_AGG
// ---------------------------------------------------------------------------

/// Orders in key order: a tie of `at` in `b`, a null `by`, null and empty
/// tags, null booleans, a group (`c`) where every conditional sees nothing.
fn order_docs() -> Vec<Value> {
    vec![
        json!({"_key": "o1", "cust": "a", "status": "paid", "total": 10, "at": 3, "tag": "x", "ok": true}),
        json!({"_key": "o2", "cust": "a", "status": "cancelled", "total": 5, "at": 1, "tag": "y", "ok": true}),
        json!({"_key": "o3", "cust": "a", "status": "paid", "total": 7, "at": 2, "tag": "x", "ok": false}),
        json!({"_key": "o4", "cust": "b", "status": "paid", "total": 20, "at": 5, "tag": null, "ok": true}),
        json!({"_key": "o5", "cust": "b", "status": "new", "total": null, "at": 4, "tag": "z", "ok": null}),
        json!({"_key": "o6", "cust": "b", "status": "shipped", "total": 20, "at": 5, "tag": "z", "ok": true}),
        json!({"_key": "o7", "cust": "c", "status": "new", "total": 1, "at": null, "tag": "", "ok": null}),
    ]
}

const NEW_AGGREGATES: &str = "last = ARG_MAX(o.status, o.at), earliest = ARG_MIN(o.status, o.at), \
     paid = COUNT_IF(o.status == 'paid'), paid_total = SUM_IF(o.total, o.status == 'paid'), \
     paid_avg = AVG_IF(o.total, o.status == 'paid'), paid_min = MIN_IF(o.total, o.status == 'paid'), \
     paid_max = MAX_IF(o.total, o.status == 'paid'), \
     paid_tags = COUNT_DISTINCT_IF(o.tag, o.status == 'paid'), \
     any_tag = ANY_VALUE(o.tag), first_tag = FIRST(o.tag), last_tag = LAST(o.tag), \
     all_ok = BOOL_AND(o.ok), some_ok = BOOL_OR(o.ok), \
     tags = STRING_AGG(o.tag, ', '), dtags = STRING_AGG(o.tag, '|', true), \
     totals = STRING_AGG(o.total)";

const NEW_FIELDS: &str = "last, earliest, paid, paid_total, paid_avg, paid_min, paid_max, \
     paid_tags, any_tag, first_tag, last_tag, all_ok, some_ok, tags, dtags, totals";

#[test]
fn new_aggregates_answer_what_the_rows_say() {
    let (engine, _tmp) = engine_with(
        order_docs()
            .into_iter()
            .map(|mut d| {
                d["padding"] = json!("p".repeat(40));
                d
            })
            .collect(),
    );
    let binds = BindVars::new();
    let q = format!(
        "FOR o IN c COLLECT cust = o.cust AGGREGATE {NEW_AGGREGATES} RETURN {{cust, {NEW_FIELDS}}}"
    );
    let groups = same_everywhere(&engine, &q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(
        groups,
        vec![
            json!({"cust": "a", "last": "paid", "earliest": "cancelled", "paid": 2,
                   "paid_total": 17, "paid_avg": 8.5, "paid_min": 7, "paid_max": 10,
                   "paid_tags": 1, "any_tag": "x", "first_tag": "x", "last_tag": "x",
                   "all_ok": false, "some_ok": true, "tags": "x, y, x", "dtags": "x|y",
                   "totals": "10,5,7"}),
            // `at` 5 twice: the earlier row's status. A null tag is skipped
            // by ANY_VALUE and STRING_AGG, kept by FIRST, and counted as a
            // value by COUNT_DISTINCT_IF, as COUNT_DISTINCT counts it.
            json!({"cust": "b", "last": "paid", "earliest": "new", "paid": 1,
                   "paid_total": 20, "paid_avg": 20.0, "paid_min": 20, "paid_max": 20,
                   "paid_tags": 1, "any_tag": "z", "first_tag": null, "last_tag": "z",
                   "all_ok": true, "some_ok": true, "tags": "z, z", "dtags": "z",
                   "totals": "20,20"}),
            // Nothing passes the conditions: SUM of no row is 0, the others
            // null or 0. An empty string is a value.
            json!({"cust": "c", "last": null, "earliest": null, "paid": 0,
                   "paid_total": 0, "paid_avg": null, "paid_min": null, "paid_max": null,
                   "paid_tags": 0, "any_tag": "", "first_tag": "", "last_tag": "",
                   "all_ok": null, "some_ok": null, "tags": "", "dtags": "",
                   "totals": "1"}),
        ]
    );

    // A conditional aggregate is the aggregate of the rows that pass, which
    // a ternary to null gives for those that skip null; COUNT_DISTINCT
    // counts null, so its ternary does not.
    let pairs = [
        ("SUM_IF(o.total, o.ok)", "SUM(o.ok ? o.total : null)"),
        ("AVG_IF(o.total, o.ok)", "AVG(o.ok ? o.total : null)"),
        ("MIN_IF(o.at, o.ok)", "MIN(o.ok ? o.at : null)"),
        ("MAX_IF(o.at, o.ok)", "MAX(o.ok ? o.at : null)"),
        ("COUNT_IF(o.ok)", "SUM(o.ok ? 1 : 0)"),
    ];
    for (conditional, ternary) in pairs {
        let a = same_everywhere(
            &engine,
            &format!(
                "FOR o IN c COLLECT cust = o.cust AGGREGATE x = {conditional} RETURN [cust, x]"
            ),
            &binds,
        )
        .unwrap();
        let b = same_everywhere(
            &engine,
            &format!("FOR o IN c COLLECT cust = o.cust AGGREGATE x = {ternary} RETURN [cust, x]"),
            &binds,
        )
        .unwrap();
        assert_eq!(a, b, "{conditional} against {ternary}");
    }

    // MIN_BY / MAX_BY name the same aggregates; with no group variable, one
    // row over every order.
    let all = same_everywhere(
        &engine,
        "FOR o IN c COLLECT AGGREGATE hi = MAX_BY(o._key, o.total), lo = MIN_BY(o._key, o.total), \
         f = FIRST(o._key), l = LAST(o._key), s = GROUP_CONCAT(o.status, '/', true), \
         e = EVERY(o.status != 'refunded') RETURN {hi, lo, f, l, s, e}",
        &binds,
    )
    .unwrap();
    assert_eq!(
        all,
        vec![json!({"hi": "o4", "lo": "o7", "f": "o1", "l": "o7",
                    "s": "paid/cancelled/new/shipped", "e": true})]
    );

    // Over no row: one row, each aggregate's empty value.
    let none = same_everywhere(
        &engine,
        "FOR o IN c FILTER false COLLECT AGGREGATE a = ARG_MAX(o.status, o.at), n = COUNT_IF(o.ok), \
         s = SUM_IF(o.total, o.ok), f = FIRST(o.tag), b = BOOL_OR(o.ok), t = STRING_AGG(o.tag) \
         RETURN {a, n, s, f, b, t}",
        &binds,
    )
    .unwrap();
    assert_eq!(
        none,
        vec![json!({"a": null, "n": 0, "s": 0, "f": null, "b": null, "t": null})]
    );
}

#[test]
fn new_aggregates_under_rollup_and_into() {
    let (engine, _tmp) = engine_with(order_docs());
    let binds = BindVars::new();
    let rows = same_everywhere(
        &engine,
        "FOR o IN c COLLECT cust = o.cust ROLLUP AGGREGATE f = FIRST(o.tag), l = LAST(o.tag), \
         s = STRING_AGG(o.tag), am = ARG_MAX(o.status, o.at), n = COUNT_IF(o.ok), \
         t = SUM_IF(o.total, o.status == 'paid'), b = BOOL_AND(o.ok) \
         RETURN {cust, f, l, s, am, n, t, b}",
        &binds,
    )
    .unwrap();
    // The grand total is what the same aggregates give over every row: a
    // subtotal keeps the rows' order, not its groups'.
    let whole = same_everywhere(
        &engine,
        "FOR o IN c COLLECT AGGREGATE f = FIRST(o.tag), l = LAST(o.tag), s = STRING_AGG(o.tag), \
         am = ARG_MAX(o.status, o.at), n = COUNT_IF(o.ok), \
         t = SUM_IF(o.total, o.status == 'paid'), b = BOOL_AND(o.ok) \
         RETURN {cust: null, f, l, s, am, n, t, b}",
        &binds,
    )
    .unwrap();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[3], whole[0]);
    assert_eq!(
        whole[0],
        json!({"cust": null, "f": "x", "l": "", "s": "x,y,x,z,z,", "am": "paid", "n": 4,
               "t": 37, "b": false})
    );

    // Beside INTO, which keeps the rows.
    same_everywhere(
        &engine,
        "FOR o IN c COLLECT cust = o.cust INTO g AGGREGATE f = FIRST(o._key) \
         RETURN {cust, f, n: LENGTH(g)}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn new_aggregates_give_the_sequential_answer_in_parallel() {
    let (engine, _tmp) = engine_with(tricky_docs(3_000));
    let binds = BindVars::new();
    // `x` repeats, so ARG_MIN and ARG_MAX meet ties in every key range: the
    // earliest row's key must come out, as on one thread.
    let q = "FOR d IN c COLLECT g = d.g AGGREGATE am = ARG_MAX(d._key, d.x), \
         an = ARG_MIN(d._key, d.x), f = FIRST(d._key), l = LAST(d._key), \
         av = ANY_VALUE(d.status), ci = COUNT_IF(d.status == 'paid'), \
         si = SUM_IF(d.amount, d.status == 'paid'), mi = MIN_IF(d.x, d.status == 'late'), \
         cd = COUNT_DISTINCT_IF(d.status, d.x > 40), ba = BOOL_AND(d.flags), \
         bo = BOOL_OR(d.flags > 250), s = STRING_AGG(d.status, '', true) \
         RETURN {g, am, an, f, l, av, ci, si, mi, cd, ba, bo, s}";
    let groups = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(groups.len(), 7, "{groups:?}");

    let coll = engine
        .get_database(DB)
        .unwrap()
        .get_collection("c")
        .unwrap();
    if coll.supports_parallel_scan() {
        // They merge exactly, so they are read on several threads when the
        // typed reader reads their arguments: a field each. A pair
        // (`ARG_MAX(v, by)`, `SUM_IF(x, c)`) is evaluated on the decoded
        // document, on one thread, with the same answer (above).
        let q = "FOR d IN c COLLECT g = d.g AGGREGATE f = FIRST(d.amount), l = LAST(d.x), \
             av = ANY_VALUE(d.status), ba = BOOL_AND(d.flags), bo = BOOL_OR(d.x), \
             s = STRING_AGG(d.status, '', true) RETURN {g, f, l, av, ba, bo, s}";
        same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
        let parallel = |note: &str| note.contains("key ranges read in parallel");
        let (mut note, _) = notes(&engine, q, PARALLEL, &binds);
        for _ in 0..20 {
            if parallel(&note) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            note = notes(&engine, q, PARALLEL, &binds).0;
        }
        assert!(parallel(&note), "{note}");
    }
}

#[test]
fn new_aggregates_refuse_a_wrong_number_of_arguments() {
    for (q, message) in [
        (
            "FOR o IN c COLLECT AGGREGATE a = ARG_MAX(o.v) RETURN a",
            "takes two arguments",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = SUM_IF(o.v) RETURN a",
            "takes two arguments",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = ARG_MIN() RETURN a",
            "takes two arguments",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = MAX_IF(o.v, o.ok, 1) RETURN a",
            "takes two arguments",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = FIRST(o.v, 1) RETURN a",
            "takes one argument",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = STRING_AGG(o.v, ',', true, 1) RETURN a",
            "optionally a separator",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE a = STRING_AGG(o.v, o.sep) RETURN a",
            "a constant or a bind variable",
        ),
    ] {
        let err = parse(q).expect_err(q).to_string();
        assert!(err.contains(message), "{q}: {err}");
    }
    // Without an argument they are unknown, as SUM() is.
    let (engine, _tmp) = engine_with(order_docs());
    let err = run(
        &engine,
        "FOR o IN c COLLECT AGGREGATE a = BOOL_AND() RETURN a",
        false,
        &BindVars::new(),
    )
    .unwrap_err();
    assert!(err.contains("BOOL_AND"), "{err}");
}

// ---------------------------------------------------------------------------
// DEC_SUM: exact decimals (card #1139)
// ---------------------------------------------------------------------------

#[test]
fn dec_sum_is_exact_on_every_path() {
    // 3,000 lines of 0.10, 0.20 and 19.90 per customer: a float SUM drifts,
    // DEC_SUM lands on the cent whichever path folds it.
    let docs: Vec<Value> = (0..3000)
        .map(|i| {
            let amount = ["0.10", "0.20", "19.90"][i % 3];
            let cust = ["a", "b"][i % 2];
            json!({"_key": format!("l{i:05}"), "cust": cust, "amount": amount,
                   "padding": "p".repeat(40)})
        })
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let q = "FOR l IN c COLLECT cust = l.cust AGGREGATE total = DEC_SUM(l.amount), \
             n = COUNT() RETURN {cust, total, n}";
    let groups = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    // 1,500 lines each; a: 500 × (0.10 + 19.90) + 500 × 0.20 = 10100.00…
    assert_eq!(
        groups,
        vec![
            json!({"cust": "a", "total": "10100.00", "n": 1500}),
            json!({"cust": "b", "total": "10100.00", "n": 1500}),
        ]
    );
    // A subtotal over every group.
    let q = "FOR l IN c COLLECT cust = l.cust ROLLUP AGGREGATE total = DEC_SUM(l.amount) \
             RETURN {cust, total}";
    let rows = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    assert!(
        rows.contains(&json!({"cust": null, "total": "20200.00"})),
        "{rows:?}"
    );
}

#[test]
fn dec_sum_fails_on_a_value_that_is_not_a_decimal() {
    let (engine, _tmp) = engine_with(vec![
        json!({"_key": "a", "k": 1, "amount": "1.50"}),
        json!({"_key": "b", "k": 1, "amount": null}),
        json!({"_key": "c", "k": 1, "amount": 0.1}),
    ]);
    let binds = BindVars::new();
    let q = "FOR l IN c COLLECT k = l.k AGGREGATE total = DEC_SUM(l.amount) RETURN total";
    let err = same_everywhere(&engine, q, &binds).unwrap_err();
    assert!(err.contains("is a float"), "{err}");
    // Nulls alone are skipped.
    let q = "FOR l IN c FILTER l._key != 'c' COLLECT k = l.k AGGREGATE total = DEC_SUM(l.amount) \
             RETURN total";
    assert_eq!(
        same_everywhere(&engine, q, &binds).unwrap(),
        vec![json!("1.50")]
    );
}

// ---------------------------------------------------------------------------
// Ordered, bounded aggregates: ARRAY_AGG / COLLECT_LIST / STRING_AGG with
// ORDER BY … LIMIT n (card #1136)
// ---------------------------------------------------------------------------

#[test]
fn ordered_aggregates_keep_the_first_n_in_their_order() {
    let (engine, _tmp) = engine_with(order_docs());
    let binds = BindVars::new();
    // The two latest orders per customer, latest first; `at` 5 twice in
    // `b`: the earlier row first. A null `at` sorts first ascending, last
    // descending.
    let q = "FOR o IN c COLLECT cust = o.cust AGGREGATE \
             last2 = ARRAY_AGG(o._key ORDER BY o.at DESC LIMIT 2), \
             by_at = ARRAY_AGG(o._key ORDER BY o.at), \
             tags = STRING_AGG(o.tag, '|' ORDER BY o.at DESC), \
             cheapest = COLLECT_LIST(o.total ORDER BY o.total, o.at LIMIT 1) \
             RETURN {cust, last2, by_at, tags, cheapest}";
    let groups = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(
        groups,
        vec![
            json!({"cust": "a", "last2": ["o1", "o3"], "by_at": ["o2", "o3", "o1"],
                   "tags": "x|x|y", "cheapest": [5]}),
            json!({"cust": "b", "last2": ["o4", "o6"], "by_at": ["o5", "o4", "o6"],
                   "tags": "z|z", "cheapest": [null]}),
            json!({"cust": "c", "last2": ["o7"], "by_at": ["o7"], "tags": "", "cheapest": [1]}),
        ]
    );
    // ARRAY_AGG without ORDER BY is COLLECT_LIST.
    let q = "FOR o IN c COLLECT cust = o.cust AGGREGATE a = ARRAY_AGG(o._key), \
             l = COLLECT_LIST(o._key) RETURN a == l";
    assert!(same_everywhere(&engine, q, &binds)
        .unwrap()
        .iter()
        .all(|v| v == &json!(true)));
}

#[test]
fn an_ordered_aggregate_over_a_large_group_stays_right() {
    // 3,000 payments over two customers: the three largest each, after
    // the group has been cut back many times.
    let docs: Vec<Value> = (0..3000)
        .map(|i| {
            let cust = ["a", "b"][i % 2];
            json!({"_key": format!("p{i:05}"), "cust": cust, "amount": (i * 7919) % 3001,
                   "padding": "p".repeat(40)})
        })
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let q = "FOR p IN c COLLECT cust = p.cust \
             AGGREGATE top3 = ARRAY_AGG(p.amount ORDER BY p.amount DESC LIMIT 3) \
             RETURN {cust, top3}";
    let got = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    // The materialising INTO form, written the long way, agrees.
    let want = run(
        &engine,
        "FOR p IN c COLLECT cust = p.cust INTO g \
         RETURN {cust, top3: (FOR x IN g[*].p SORT x.amount DESC LIMIT 3 RETURN x.amount)}",
        false,
        &binds,
    )
    .unwrap();
    assert_eq!(got, want);
    // With a subtotal over every customer.
    let q = "FOR p IN c COLLECT cust = p.cust ROLLUP \
             AGGREGATE top3 = ARRAY_AGG(p.amount ORDER BY p.amount DESC LIMIT 3) \
             RETURN {cust, top3}";
    let rows = same_everywhere(&engine, q, &binds).unwrap_or_else(|e| panic!("{q}: {e}"));
    assert!(
        rows.contains(&json!({"cust": null, "top3": [3000, 2999, 2998]})),
        "{rows:?}"
    );
}

#[test]
fn ordered_aggregates_are_parsed_strictly() {
    for (q, want) in [
        (
            "FOR o IN c COLLECT AGGREGATE s = SUM(o.total ORDER BY o.at) RETURN s",
            "takes no ORDER BY",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE l = ARRAY_AGG(o.total LIMIT 2) RETURN l",
            "needs an ORDER BY",
        ),
        (
            "FOR o IN c COLLECT AGGREGATE l = ARRAY_AGG(o.total ORDER BY o.at LIMIT 0) RETURN l",
            "whole number from 1",
        ),
    ] {
        let err = parse(q).unwrap_err().to_string();
        assert!(err.contains(want), "{q}: {err}");
    }
}

#[test]
fn decimal_percentile_and_object_aggregates_on_every_path() {
    const GROUPS: [&str; 3] = ["a", "b", "c"];
    let docs: Vec<Value> = (0..600)
        .map(|i| {
            json!({
                "_key": format!("i{i:04}"),
                "g": GROUPS[i % 3],
                "amount": format!("{}.{:02}", i % 97, (i * 7) % 100),
                "paid": i % 4 != 0,
                "ms": (i * 37) % 250,
                "code": format!("k{}", i % 7),
            })
        })
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let folded = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g AGGREGATE lo = DEC_MIN(d.amount), hi = DEC_MAX(d.amount), \
         avg = DEC_AVG(d.amount, 2), raw = DEC_AVG(d.amount), paid = DEC_SUM_IF(d.amount, d.paid), \
         p = PERCENTILES(d.ms, [50, 95, 99]), med = MEDIAN(d.ms), \
         by_code = OBJECT_AGG(d.code, d._key) \
         RETURN {g, lo, hi, avg, raw, paid, p, med, by_code}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    // The same from the rows, with the array functions.
    let from_rows = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g INTO rows = d \
         RETURN {g, lo: DEC_MIN(rows[*].amount), hi: DEC_MAX(rows[*].amount), \
         avg: DEC_AVG(rows[*].amount, 2), raw: DEC_AVG(rows[*].amount), \
         paid: DEC_SUM(FILTER(rows, r -> r.paid)[*].amount), \
         p: PERCENTILES(rows[*].ms, [50, 95, 99]), med: MEDIAN(rows[*].ms), \
         by_code: FROM_ENTRIES(MAP(rows, r -> [r.code, r._key]))}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(folded.len(), 3);
    assert_eq!(folded, from_rows);
    // MIN on the text is not DEC_MIN: "10.xx" sorts before "9.xx".
    assert_eq!(folded[0]["lo"], json!("0.00"));
    assert_eq!(folded[0]["by_code"]["k0"], json!("i0588"));

    // A subtotal is the aggregate over its rows.
    let rolled = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g ROLLUP AGGREGATE hi = DEC_MAX(d.amount), \
         avg = DEC_AVG(d.amount, 3), s = DEC_SUM_IF(d.amount, d.paid), \
         p = PERCENTILES(d.ms, [10, 90]), o = OBJECT_AGG(d.code, d.g) RETURN {g, hi, avg, s, p, o}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let whole = same_everywhere(
        &engine,
        "FOR d IN c COLLECT AGGREGATE hi = DEC_MAX(d.amount), avg = DEC_AVG(d.amount, 3), \
         s = DEC_SUM_IF(d.amount, d.paid), p = PERCENTILES(d.ms, [10, 90]), \
         o = OBJECT_AGG(d.code, d.g) RETURN {g: null, hi, avg, s, p, o}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rolled.len(), 4);
    assert_eq!(rolled[3], whole[0]);
}

#[test]
fn decimal_aggregates_refuse_what_is_not_a_decimal() {
    let (engine, _tmp) = engine_with(vec![
        json!({"_key": "a", "x": "1.50"}),
        json!({"_key": "b", "x": 2.5}),
    ]);
    let binds = BindVars::new();
    for q in [
        "FOR d IN c COLLECT AGGREGATE m = DEC_MAX(d.x) RETURN m",
        "FOR d IN c COLLECT AGGREGATE m = DEC_AVG(d.x) RETURN m",
        "FOR d IN c COLLECT AGGREGATE m = DEC_SUM_IF(d.x, true) RETURN m",
    ] {
        let e = same_with(&engine, q, &binds).expect_err(q);
        assert!(e.contains("float"), "{q}: {e}");
    }
    let e = same_with(
        &engine,
        "FOR d IN c COLLECT AGGREGATE m = DEC_AVG(d.x, 40) RETURN m",
        &binds,
    )
    .expect_err("scale");
    assert!(e.contains("scale"), "{e}");
    let e = same_with(
        &engine,
        "FOR d IN c COLLECT AGGREGATE m = PERCENTILES(d.x, 50) RETURN m",
        &binds,
    )
    .expect_err("ranks");
    assert!(e.contains("ranks"), "{e}");
}

#[test]
fn approximate_percentiles_from_a_sketch_on_every_path() {
    // Card #1142.
    const GROUPS: [&str; 3] = ["a", "b", "c"];
    let docs: Vec<Value> = (0..3_000)
        .map(|i| {
            json!({
                "_key": format!("k{i:05}"),
                "g": GROUPS[i % 3],
                "ms": ((i * 7919) % 5003) as f64 / 3.0 + 1.0,
            })
        })
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let approx = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g AGGREGATE p95 = APPROX_PERCENTILE(d.ms, 95), \
         ps = APPROX_PERCENTILES(d.ms, [50, 99]) RETURN {g, p95, ps}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    // Against the exact value of the same rank (round(p/100 · (n-1))).
    let exact = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g INTO rows = d.ms \
         RETURN {g, p95: APPROX_PERCENTILE(rows, 95), \
                 ps: [APPROX_PERCENTILE(rows, 50), APPROX_PERCENTILE(rows, 99)]}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(approx.len(), 3);
    let near = |a: &Value, b: &Value| {
        let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
        (a - b).abs() <= 0.0101 * b.abs()
    };
    for (a, e) in approx.iter().zip(&exact) {
        assert!(near(&a["p95"], &e["p95"]), "{a} vs {e}");
        assert!(near(&a["ps"][0], &e["ps"][0]), "{a} vs {e}");
        assert!(near(&a["ps"][1], &e["ps"][1]), "{a} vs {e}");
    }
    // A subtotal is the sketch of all its rows.
    let rolled = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g ROLLUP AGGREGATE p = APPROX_PERCENTILE(d.ms, 90) RETURN p",
        &binds,
    )
    .unwrap();
    let whole = same_everywhere(
        &engine,
        "FOR d IN c COLLECT AGGREGATE p = APPROX_PERCENTILE(d.ms, 90) RETURN p",
        &binds,
    )
    .unwrap();
    assert_eq!(rolled[3], whole[0]);
    for (q, message) in [
        (
            "FOR d IN c COLLECT AGGREGATE p = APPROX_PERCENTILE(d.ms, 101) RETURN p",
            "0 to 100",
        ),
        (
            "FOR d IN c COLLECT AGGREGATE p = APPROX_PERCENTILES(d.ms, 50) RETURN p",
            "ranks",
        ),
    ] {
        let e = same_with(&engine, q, &binds).expect_err(q);
        assert!(e.contains(message), "{q}: {e}");
    }
}

/// CORR and its kin, and VECTOR_AVG: the aggregate of a group is the
/// function of its rows, whichever way the COLLECT is run — their sums are
/// exact, so the split of a parallel scan does not show in the last digit.
#[test]
fn bivariate_and_vector_aggregates_on_every_path() {
    const GROUPS: [&str; 3] = ["a", "b", "c"];
    let docs: Vec<Value> = (0..600)
        .map(|i| {
            let x = (i * 37 % 101) as f64 / 7.0;
            let noise = ((i * 53) % 17) as f64 / 3.0;
            let mut doc = json!({
                "_key": format!("i{i:04}"),
                "g": GROUPS[i % 3],
                "x": x,
                "y": 2.5 * x - 4.0 + noise,
                "v": [x, noise, 1e15 - x, (i % 5) as f64 - 2.0],
            });
            // Pairs that do not count, and rows without a vector.
            match i % 41 {
                0 => doc["x"] = Value::Null,
                1 => doc["y"] = json!("n/a"),
                2 => doc["v"] = Value::Null,
                3 => {
                    doc.as_object_mut().unwrap().remove("v");
                }
                _ => {}
            }
            doc
        })
        .collect();
    let (engine, _tmp) = engine_with(docs);
    let binds = BindVars::new();
    let folded = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g AGGREGATE corr = CORR(d.y, d.x), cp = COVAR_POP(d.y, d.x), \
         cs = COVAR_SAMP(d.y, d.x), slope = REGR_SLOPE(d.y, d.x), at0 = REGR_INTERCEPT(d.y, d.x), \
         r2 = REGR_R2(d.y, d.x), centre = VECTOR_AVG(d.v), n = COUNT() \
         RETURN {g, corr, cp, cs, slope, at0, r2, centre, n}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let from_rows = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g INTO rows = d \
         LET ys = rows[*].y LET xs = rows[*].x \
         RETURN {g, corr: CORR(ys, xs), cp: COVAR_POP(ys, xs), cs: COVAR_SAMP(ys, xs), \
         slope: REGR_SLOPE(ys, xs), at0: REGR_INTERCEPT(ys, xs), r2: REGR_R2(ys, xs), \
         centre: VECTOR_AVG(rows[*].v), n: LENGTH(rows)}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(folded.len(), 3);
    assert_eq!(folded, from_rows);
    // The data is a line with a little noise: the fit finds its slope.
    for row in &folded {
        let slope = row["slope"].as_f64().unwrap();
        assert!((slope - 2.5).abs() < 0.1, "{row}");
        assert!(row["corr"].as_f64().unwrap() > 0.97, "{row}");
        assert_eq!(row["centre"].as_array().unwrap().len(), 4, "{row}");
    }

    // A subtotal is the aggregate over its rows.
    let rolled = same_everywhere(
        &engine,
        "FOR d IN c COLLECT g = d.g ROLLUP AGGREGATE corr = CORR(d.y, d.x), \
         slope = REGR_SLOPE(d.y, d.x), centre = VECTOR_AVG(d.v) RETURN {g, corr, slope, centre}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let whole = same_everywhere(
        &engine,
        "FOR d IN c COLLECT AGGREGATE corr = CORR(d.y, d.x), slope = REGR_SLOPE(d.y, d.x), \
         centre = VECTOR_AVG(d.v) RETURN {g: null, corr, slope, centre}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rolled.len(), 4);
    assert_eq!(rolled[3], whole[0]);

    // Under a condition, as any aggregate: only the rows that pass count.
    let filtered = same_everywhere(
        &engine,
        "FOR d IN c FILTER d.x > 5 COLLECT AGGREGATE corr = CORR(d.y, d.x), n = COUNT() \
         RETURN {corr, n}",
        &binds,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(filtered[0]["corr"].as_f64().unwrap() > 0.9, "{filtered:?}");
}

/// What VECTOR_AVG refuses, it refuses the same on every path: the message
/// says the smallest and the largest dimension, wherever the odd vector is.
#[test]
fn vector_avg_refuses_the_same_on_every_path() {
    let docs = |odd: Value| -> Vec<Value> {
        (0..300)
            .map(|i| {
                let v = if i == 211 { odd.clone() } else { json!([i, 1]) };
                json!({"_key": format!("i{i:04}"), "g": i % 2, "v": v})
            })
            .collect()
    };
    let binds = BindVars::new();
    for (odd, said) in [
        (
            json!([1, 2, 3]),
            "vectors must have the same dimension (from 2 to 3 here)",
        ),
        (
            json!([1]),
            "vectors must have the same dimension (from 1 to 2 here)",
        ),
        (
            json!("x"),
            "every value must be a vector (an array of numbers) or null",
        ),
        (
            json!([1, "x"]),
            "every value must be a vector (an array of numbers) or null",
        ),
        (
            json!(7),
            "every value must be a vector (an array of numbers) or null",
        ),
    ] {
        let (engine, _tmp) = engine_with(docs(odd.clone()));
        for q in [
            "FOR d IN c COLLECT AGGREGATE m = VECTOR_AVG(d.v) RETURN m",
            "FOR d IN c COLLECT g = d.g AGGREGATE m = VECTOR_AVG(d.v) RETURN m",
        ] {
            let e = same_everywhere(&engine, q, &binds).expect_err(q);
            assert!(e.contains(said), "{odd} in {q}: {e}");
        }
        // The group without the odd vector alone is fine.
        let even = same_everywhere(
            &engine,
            "FOR d IN c FILTER d.g == 0 COLLECT AGGREGATE m = VECTOR_AVG(d.v) RETURN m",
            &binds,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(even, vec![json!([149.0, 1.0])]);
    }
}
