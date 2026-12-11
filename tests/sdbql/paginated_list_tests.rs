//! Five defects found while paging lists of 81,000 to 320,000 documents per
//! customer (FILTER on the customer, SORT, LIMIT) from a Soli app:
//!
//! 1. `LIMIT 2.0, 2` ignored its offset; a whole double is now its integer
//!    and anything else that is not a whole number at least 0 is an error.
//! 2. `SORT expr @dir` takes its direction from a bind variable.
//! 3. `(@show OR cond)` is simplified with the value of `@show` before a
//!    plan is chosen, as `(false OR cond)` is.
//! 4. An index on a nested field (`facts.code`) serves `SORT d.facts.code`.
//! 5. `FILTER d._key > @k SORT d._key LIMIT n` walks the documents in key
//!    order from `@k` instead of sorting the collection.

use serde_json::{json, Value};
use solidb::parse;
use solidb::sdbql::QueryExecutor;
use solidb::storage::{IndexType, StorageEngine};
use std::collections::HashMap;
use tempfile::TempDir;

const DB: &str = "pages";

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("items".to_string(), None).unwrap();
    let items = db.get_collection("items").unwrap();
    let mut docs: Vec<Value> = (0..3000)
        .map(|i| {
            json!({
                "_key": format!("k{i}"),
                "tenant": if i % 2 == 0 { "a" } else { "b" },
                "code": format!("C{i:06}"),
                "auto": i % 10 == 0,
                "facts": {"code": format!("c{:06}", (i * 7919) % 3000)},
            })
        })
        .collect();
    // A document of tenant "a" whose nested field is missing, one whose
    // `facts` is not an object.
    docs.push(json!({"_key": "odd-missing", "tenant": "a", "code": "Z1"}));
    docs.push(json!({"_key": "odd-flat", "tenant": "a", "code": "Z2", "facts": "flat"}));
    items.insert_batch(docs).unwrap();
    for (name, fields) in [
        ("idx_tenant_code", vec!["tenant", "code"]),
        ("idx_tenant_facts_code", vec!["tenant", "facts.code"]),
    ] {
        items
            .create_index(
                name.to_string(),
                fields.into_iter().map(String::from).collect(),
                IndexType::Persistent,
                false,
            )
            .unwrap();
    }
    (engine, tmp)
}

fn exec<'a>(engine: &'a StorageEngine, binds: Value) -> QueryExecutor<'a> {
    let binds: HashMap<String, Value> = serde_json::from_value(binds).unwrap();
    QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), binds)
}

fn try_run(engine: &StorageEngine, q: &str, binds: Value) -> Result<Vec<Value>, String> {
    exec(engine, binds)
        .execute(&parse(q).unwrap_or_else(|e| panic!("parse {q}: {e:?}")))
        .map_err(|e| e.to_string())
}

fn run(engine: &StorageEngine, q: &str, binds: Value) -> Vec<Value> {
    try_run(engine, q, binds).unwrap_or_else(|e| panic!("execute {q}: {e}"))
}

/// The first collection's access type and index, and the plan's warnings.
fn plan(engine: &StorageEngine, q: &str, binds: Value) -> (String, Option<String>, Vec<String>) {
    let mut explained = exec(engine, binds).explain(&parse(q).unwrap()).unwrap();
    let first = explained.collections.remove(0);
    (first.access_type, first.index_used, explained.warnings)
}

#[test]
fn a_whole_double_is_a_limit_and_anything_else_is_an_error() {
    let (engine, _tmp) = engine();
    let cases = [
        (
            "FOR i IN 1..10 LIMIT 2, 2 RETURN i",
            json!({}),
            json!([3, 4]),
        ),
        (
            "FOR i IN 1..10 LIMIT 2.0, 2 RETURN i",
            json!({}),
            json!([3, 4]),
        ),
        (
            "FOR i IN 1..10 LIMIT @s, 2 RETURN i",
            json!({"s": 2.0}),
            json!([3, 4]),
        ),
        (
            "FOR i IN 1..10 LIMIT 0, 2.0 RETURN i",
            json!({}),
            json!([1, 2]),
        ),
        (
            "LET skip = (CEIL(45 / 20) - 1) * 20 FOR i IN 1..100 LIMIT skip, 3 RETURN i",
            json!({}),
            json!([41, 42, 43]),
        ),
        // Through the index read in SORT order and its LIMIT push-down.
        (
            "FOR d IN items FILTER d.tenant == 'a' SORT d.code LIMIT @s, 2 RETURN d._key",
            json!({"s": 2.0}),
            json!(["k4", "k6"]),
        ),
    ];
    for (q, binds, want) in cases {
        assert_eq!(Value::Array(run(&engine, q, binds)), want, "{q}");
    }
    for (q, binds) in [
        ("FOR i IN 1..10 LIMIT 2.5, 2 RETURN i", json!({})),
        ("FOR i IN 1..10 LIMIT -1, 2 RETURN i", json!({})),
        ("FOR i IN 1..10 LIMIT 0, 1.5 RETURN i", json!({})),
        ("FOR i IN 1..10 LIMIT @s, 2 RETURN i", json!({"s": "2"})),
        ("FOR i IN 1..10 LIMIT @s, 2 RETURN i", json!({"s": null})),
        (
            "FOR d IN items FILTER d.tenant == 'a' SORT d.code LIMIT @s, 2 RETURN d._key",
            json!({"s": 2.5}),
        ),
    ] {
        let err = try_run(&engine, q, binds).expect_err(q);
        assert!(err.contains("LIMIT"), "{q}: {err}");
    }
}

#[test]
fn a_sort_direction_can_be_a_bind_variable() {
    let (engine, _tmp) = engine();
    let q = "FOR d IN items FILTER d.tenant == @t SORT d.code @dir LIMIT 3 RETURN d._key";
    for (dir, written) in [("DESC", "DESC"), ("desc", "DESC"), ("Asc", "ASC")] {
        let bound = run(&engine, q, json!({"t": "a", "dir": dir}));
        let literal = run(
            &engine,
            &format!(
                "FOR d IN items FILTER d.tenant == @t SORT d.code {written} LIMIT 3 RETURN d._key"
            ),
            json!({"t": "a"}),
        );
        assert_eq!(bound, literal, "@dir = {dir}");
        let (access, index, _) = plan(&engine, q, json!({"t": "a", "dir": dir}));
        assert_eq!(
            (access.as_str(), index.as_deref()),
            ("index_sort", Some("idx_tenant_code"))
        );
    }
    assert_eq!(
        run(
            &engine,
            "FOR i IN [3, 1, 2] SORT i @d RETURN i",
            json!({"d": "DESC"})
        ),
        vec![json!(3), json!(2), json!(1)]
    );
    // In a subquery, and next to a written direction.
    assert_eq!(
        run(
            &engine,
            "RETURN (FOR p IN [[1, 'x'], [1, 'y'], [2, 'z']] SORT p[0] @a, p[1] DESC RETURN p[1])",
            json!({"a": "desc"})
        ),
        vec![json!(["z", "y", "x"])]
    );
    for (binds, needle) in [
        (
            json!({"t": "a", "dir": "up"}),
            "must be \"ASC\" or \"DESC\"",
        ),
        (
            json!({"t": "a", "dir": true}),
            "must be \"ASC\" or \"DESC\"",
        ),
        (json!({"t": "a"}), "@dir"),
    ] {
        let err = try_run(&engine, q, binds.clone()).expect_err("bad direction");
        assert!(err.contains(needle), "{binds}: {err}");
        let explain = exec(&engine, binds).explain(&parse(q).unwrap());
        assert!(explain.is_err(), "explain accepted a bad direction");
    }
    // The parsed tree is shared whatever the values: one parse, two runs.
    let parsed = parse(q).unwrap();
    let desc = exec(&engine, json!({"t": "a", "dir": "DESC"}))
        .execute(&parsed)
        .unwrap();
    let asc = exec(&engine, json!({"t": "a", "dir": "ASC"}))
        .execute(&parsed)
        .unwrap();
    assert_ne!(desc, asc);
    assert_eq!(
        asc,
        run(&engine, &q.replace("@dir", "ASC"), json!({"t": "a"}))
    );
}

#[test]
fn a_bound_boolean_in_an_or_is_simplified_before_planning() {
    let (engine, _tmp) = engine();
    let count = |cond: &str| {
        format!(
            "FOR d IN items FILTER d.tenant == @t AND {cond} COLLECT WITH COUNT INTO n RETURN n"
        )
    };
    let folded = |q: &str, binds: Value| {
        let (_, _, warnings) = plan(&engine, q, binds);
        warnings.iter().any(|w| w.contains("from the stored bytes"))
    };
    let plain = count("d.auto != true");
    assert!(folded(&plain, json!({"t": "a"})));
    let want_off = run(&engine, &plain, json!({"t": "a"}));
    let want_all = run(
        &engine,
        "FOR d IN items FILTER d.tenant == @t COLLECT WITH COUNT INTO n RETURN n",
        json!({"t": "a"}),
    );
    for (cond, binds, want) in [
        (
            "(@show OR d.auto != true)",
            json!({"t": "a", "show": false}),
            &want_off,
        ),
        (
            "(@show OR d.auto != true)",
            json!({"t": "a", "show": true}),
            &want_all,
        ),
        (
            "(d.auto != true OR @show)",
            json!({"t": "a", "show": false}),
            &want_off,
        ),
        (
            "(@x == false OR d.auto != true)",
            json!({"t": "a", "x": true}),
            &want_off,
        ),
        (
            "(LENGTH(@ids) == 0 OR d.auto != true)",
            json!({"t": "a", "ids": [1]}),
            &want_off,
        ),
        (
            "(@on AND d.auto != true)",
            json!({"t": "a", "on": true}),
            &want_off,
        ),
        ("(false OR d.auto != true)", json!({"t": "a"}), &want_off),
    ] {
        let q = count(cond);
        assert_eq!(&run(&engine, &q, binds.clone()), want, "{cond} {binds}");
        assert!(
            folded(&q, binds.clone()),
            "{cond} {binds}: {:?}",
            plan(&engine, &q, binds.clone()).2
        );
    }
    assert_eq!(
        run(
            &engine,
            &count("(@on AND d.auto != true)"),
            json!({"t": "a", "on": false})
        ),
        vec![json!(0)]
    );
    // One parsed tree, two values: the plan of one is not the other's.
    let parsed = parse(&count("(@show OR d.auto != true)")).unwrap();
    let off = exec(&engine, json!({"t": "a", "show": false}))
        .execute(&parsed)
        .unwrap();
    let on = exec(&engine, json!({"t": "a", "show": true}))
        .execute(&parsed)
        .unwrap();
    let off_again = exec(&engine, json!({"t": "a", "show": false}))
        .execute(&parsed)
        .unwrap();
    assert_eq!((&off, &on, &off_again), (&want_off, &want_all, &want_off));
    // Outside a condition `false OR x` is a boolean, not `x`.
    assert_eq!(
        run(&engine, "RETURN @f OR 5", json!({"f": false})),
        vec![json!(true)]
    );
    // A bind variable that was not sent is still an error.
    assert!(try_run(
        &engine,
        &count("(@show OR d.auto != true)"),
        json!({"t": "a"})
    )
    .is_err());
}

#[test]
fn an_index_on_a_nested_field_serves_a_sort() {
    let (engine, _tmp) = engine();
    for dir in ["ASC", "DESC"] {
        let q = format!(
            "FOR d IN items FILTER d.tenant == @t SORT d.facts.code {dir} LIMIT 40, 25 RETURN d._key"
        );
        let (access, index, _) = plan(&engine, &q, json!({"t": "a"}));
        assert_eq!(
            (access.as_str(), index.as_deref()),
            ("index_sort", Some("idx_tenant_facts_code"))
        );
        // The same rows as a sort no index can serve, missing and non-object
        // `facts` included (they sort first ascending, last descending).
        let opaque = q.replace("SORT d.facts.code", "SORT TO_ARRAY(d.facts.code)");
        assert_eq!(
            run(&engine, &q, json!({"t": "a"})),
            run(&engine, &opaque, json!({"t": "a"})),
            "{dir}"
        );
        let edge = q.replace("LIMIT 40, 25", "LIMIT 0, 3");
        assert_eq!(
            run(&engine, &edge, json!({"t": "a"})),
            run(
                &engine,
                &edge.replace("SORT d.facts.code", "SORT TO_ARRAY(d.facts.code)"),
                json!({"t": "a"})
            ),
            "{dir} first rows"
        );
    }
}

#[test]
fn a_key_page_walks_the_documents_in_key_order() {
    let (engine, _tmp) = engine();
    // Deleted documents in the middle of the walk, and at both ends.
    run(
        &engine,
        "FOR d IN items FILTER d._key >= 'k15' AND d._key < 'k17' REMOVE d IN items",
        json!({}),
    );
    run(&engine, "REMOVE 'k0' IN items", json!({}));
    run(&engine, "REMOVE 'odd-missing' IN items", json!({}));
    let q = "FOR d IN items FILTER d._key > @k SORT d._key LIMIT 50 RETURN d._key";
    let (access, index, _) = plan(&engine, q, json!({"k": "k1"}));
    assert_eq!(
        (access.as_str(), index.as_deref()),
        ("index_sort", Some("primary key"))
    );
    // Every page, through to the end, is what a full sort gives.
    let all = run(
        &engine,
        "FOR d IN items SORT CONCAT(d._key, '') RETURN d._key",
        json!({}),
    );
    let mut seen = Vec::new();
    let mut after = String::new();
    loop {
        let page = run(&engine, q, json!({"k": after}));
        if page.is_empty() {
            break;
        }
        after = page.last().unwrap().as_str().unwrap().to_string();
        seen.extend(page);
    }
    assert_eq!(seen, all);
    for (q, binds) in [
        ("FOR d IN items FILTER d._key < @k SORT d._key DESC LIMIT 7 RETURN d._key", json!({"k": "k2"})),
        ("FOR d IN items FILTER d._key < @k SORT d._key DESC LIMIT 7 RETURN d._key", json!({"k": "k17"})),
        ("FOR d IN items FILTER d._key < @k SORT d._key DESC LIMIT 7 RETURN d._key", json!({"k": "k1"})),
        ("FOR d IN items FILTER d._key > @k AND d._key < @e SORT d._key DESC LIMIT 7 RETURN d._key", json!({"k": "k15", "e": "k17"})),
        ("FOR d IN items FILTER d._key <= @k SORT d._key DESC LIMIT 7 RETURN d._key", json!({"k": "k10"})),
        ("FOR d IN items FILTER d._key >= @k SORT d._key LIMIT 7 RETURN d._key", json!({"k": "k10"})),
        ("FOR d IN items FILTER d._key > @k AND d._key < @e SORT d._key LIMIT 7, 7 RETURN d._key", json!({"k": "k1", "e": "k2"})),
        ("FOR d IN items FILTER d._key > @k AND d.tenant == 'b' SORT d._key LIMIT 7 RETURN d", json!({"k": "k1"})),
        ("FOR d IN items FILTER d._key > @k SORT d._key LIMIT 7 RETURN d._key", json!({"k": 5})),
        ("FOR d IN items FILTER d._key > @k SORT d._key LIMIT 7 RETURN d._key", json!({"k": "zzz"})),
    ] {
        let opaque = q.replacen("SORT d._key", "SORT CONCAT(d._key, '')", 1);
        assert_eq!(run(&engine, q, binds.clone()), run(&engine, &opaque, binds.clone()), "{q} {binds}");
    }
}
