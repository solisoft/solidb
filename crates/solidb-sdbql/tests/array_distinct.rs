use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

fn measure(label: &str, run: impl Fn()) {
    run();
    let mut times = Vec::with_capacity(21);
    for _ in 0..21 {
        let start = Instant::now();
        run();
        times.push(start.elapsed());
    }
    times.sort();
    println!("{label} {:?} {:?}", times[10], times[19]);
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8, 42_260] {
        let ids = (0..n)
            .map(|i| json!(format!("xl20-P{:06}", (i * 7919) % n + 1)))
            .collect::<Vec<_>>();
        let states = ["open", "closed", "pending", "late"];
        let rows = ids.iter().enumerate().map(|(i, id)| {
            json!({"scope": id, "status": states[i % 4], "active": i % 4 != 3, "work": {"hours": i % 10}})
        }).collect();
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("ids".into(), Value::Array(ids)),
                ("rows".into(), Value::Array(rows)),
            ]
            .into(),
        );
        println!("{n} bound documents");
        for (expr, expected) in [
            ("UNIQUE(MAP(@rows, r -> r.status))", json!(states)),
            (
                "SORTED_UNIQUE(MAP(FILTER(@rows, r -> r.active), r -> r.status))",
                json!(["closed", "open", "pending"]),
            ),
            ("LENGTH(UNIQUE(MAP(@rows, r -> r.scope)))", json!(n)),
            ("COUNT(SORTED_UNIQUE(MAP(@rows, r -> r.scope)))", json!(n)),
            (
                "@rows |> MAP(r -> r.status) |> SORTED_UNIQUE() |> COUNT()",
                json!(4),
            ),
            ("LENGTH(DISTINCT_BY(@rows, r -> r.scope))", json!(n)),
            ("COUNT(DISTINCT_BY(@rows, 'scope'))", json!(n)),
            (
                "COUNT_DISTINCT_BY(FILTER(@rows, r -> r.active), 'status')",
                json!(3),
            ),
            ("LENGTH(UNIQUE(@ids))", json!(n)),
            ("COUNT_DISTINCT(MAP(@rows, r -> r.scope))", json!(n)),
        ] {
            let query = parse(&format!("RETURN {expr}")).unwrap();
            measure(expr, || {
                assert_eq!(
                    exec.execute(&query).unwrap().as_slice(),
                    std::slice::from_ref(&expected)
                )
            });
        }
    }
}

fn run(exec: &QueryExecutor<'_>, expr: &str) -> Value {
    let q = parse(&format!("RETURN {expr}")).unwrap();
    let result = exec.execute(&q).unwrap_or_else(|e| panic!("{expr}: {e}"));
    assert_eq!(result.len(), 1);
    result.into_iter().next().unwrap()
}

#[test]
fn keep_first_representatives_before_sorting_or_counting() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let a = 1u64 << 53;
    let b = a + 1;
    let f = a as f64;
    // The float matches both integers, but the integers are different.
    for (keys, first) in [
        (json!([]), json!([])),
        (json!([b, f, a]), json!([b, a])),
        (json!([f, b, a]), json!([f])),
        (
            json!([null, true, 1.0, 1, "1", -0.0, 0, false, null, [2], [2.0], {"k": 3.0}, {"k": 3}]),
            json!([null, true, 1.0, "1", -0.0, false, [2], {"k": 3.0}]),
        ),
    ] {
        let keys = keys.as_array().unwrap();
        let rows = keys
            .iter()
            .enumerate()
            .map(|(i, k)| json!({"i":i, "k":k}))
            .collect();
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("rows".into(), Value::Array(rows)),
                ("keys".into(), Value::Array(keys.clone())),
            ]
            .into(),
        );
        let sorted = run(&exec, "CALL('SORTED_UNIQUE', @keys)");
        let count = json!(first.as_array().unwrap().len());
        for expr in [
            "UNIQUE(MAP(@rows, r -> r.k))",
            "@rows |> MAP(r -> r.k) |> UNIQUE()",
            "UNIQUE(@rows |> MAP(r -> r.k))",
        ] {
            assert_eq!(run(&exec, expr).to_string(), first.to_string(), "{expr}");
        }
        for expr in [
            "SORTED_UNIQUE(MAP(@rows, r -> r.k))",
            "@rows |> MAP(r -> r.k) |> SORTED_UNIQUE()",
        ] {
            assert_eq!(run(&exec, expr).to_string(), sorted.to_string(), "{expr}");
        }
        for expr in [
            "LENGTH(UNIQUE(MAP(@rows, r -> r.k)))",
            "COUNT(@rows |> MAP(r -> r.k) |> SORTED_UNIQUE())",
            "SORTED_UNIQUE(@keys) |> LENGTH()",
            "@keys |> UNIQUE() |> COUNT()",
            "COUNT(DISTINCT_BY(@rows, 'k'))",
            "LENGTH(ARRAY_UNIQUE_BY(@rows, r -> r.k))",
            "@rows |> DISTINCT_BY(r -> r.k) |> COUNT()",
            "COUNT_DISTINCT_BY(FILTER(@rows, r -> r.i >= 0), r -> r.k)",
        ] {
            assert_eq!(run(&exec, expr), count, "{expr}");
        }
    }
}

#[test]
fn growth_keeps_colliding_keys_and_scalar_lengths() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let a = 1u64 << 53;
    let b = a + 1;
    let mut keys = vec![json!(a), json!(b)];
    keys.extend((0..80).map(|i| json!(i)));
    let expected = Value::Array(keys.clone());
    // Both integer representatives must still be reachable after a resize.
    keys.extend([json!(a), json!(b), json!(a as f64)]);
    let rows = keys.into_iter().map(|key| json!({"k": key})).collect();
    let exec = QueryExecutor::with_bind_vars(&engine, [("rows".into(), Value::Array(rows))].into());
    assert_eq!(run(&exec, "UNIQUE(MAP(@rows, r -> r.k))"), expected);
    assert_eq!(run(&exec, "COUNT(DISTINCT_BY(@rows, 'k'))"), json!(82));
    // LENGTH sees the two digits of the scalar count.
    assert_eq!(
        run(&exec, "LENGTH(COUNT_DISTINCT_BY(@rows, 'k'))"),
        json!(2)
    );
    assert_eq!(
        run(&exec, "@rows |> COUNT_DISTINCT_BY(r -> r.k) |> COUNT()"),
        json!(2)
    );
}

#[test]
fn filtered_documents_keep_the_right_row_and_path_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows = json!([
        {"i":0,"x":{"k":1}},
        {"i":1,"x":{"k":2},"x.k":5,"items":[{"id":"a"}]},
        {"i":2},
        {"i":3,"x":{"k":null},"items":[{"id":"a"}]},
        {"i":4,"x":{"k":2},"x.k":7,"items":[{"id":"b"}]},
        {"i":5,"x":{"k":1}}
    ]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("rows".into(), rows.clone()), ("path".into(), json!("x.k"))].into(),
    );
    let first = json!([rows[1], rows[2], rows[5]]);
    for expr in [
        "DISTINCT_BY(FILTER(@rows, r -> r.i > 0), @path)",
        "FILTER(@rows, r -> r.i > 0) |> ARRAY_UNIQUE_BY(r -> r.x.k)",
        "DISTINCT_BY(@rows |> DROP(1), r -> r.x.k)",
    ] {
        assert_eq!(run(&exec, expr), first, "{expr}");
    }
    assert_eq!(
        run(&exec, "DROP(@rows, 1) |> DISTINCT_BY('items.0.id')"),
        json!([rows[1], rows[2], rows[4]])
    );
    assert_eq!(
        run(
            &exec,
            "SORTED_UNIQUE(FILTER_MAP(@rows, r -> r.i > 0, r -> r.x.k))"
        ),
        json!([null, 1, 2])
    );
    assert_eq!(
        run(&exec, "COUNT_DISTINCT_BY(DROP(@rows, 1), @path)"),
        json!(3)
    );
    assert_eq!(
        run(
            &exec,
            "COUNT(DISTINCT_BY(@rows |> DROP(1), r -> r[\"x.k\"]))"
        ),
        json!(4)
    );
    let q = parse("FOR lo IN [0,2,5,6] RETURN @rows |> FILTER(r -> r.i >= lo) |> DISTINCT_BY(@path) |> LENGTH()").unwrap();
    assert_eq!(
        exec.execute(&q).unwrap(),
        [json!(3), json!(3), json!(1), json!(0)]
    );
}

#[test]
fn preserve_null_validation_and_late_errors() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("rows".into(), json!([1, 2, 3])),
            ("nil".into(), Value::Null),
        ]
        .into(),
    );
    for expr in [
        "LENGTH(SORTED_UNIQUE(@nil))",
        "COUNT(DISTINCT_BY(@nil, 'k'))",
        "LENGTH(UNIQUE(FILTER(@rows, x -> x < 0)))",
    ] {
        assert_eq!(run(&exec, expr), json!(0), "{expr}");
    }
    for (expr, message) in [
        ("@nil |> UNIQUE() |> LENGTH()", "UNIQUE: argument must be an array"),
        ("COUNT(DISTINCT_BY(@nil, r -> r.k))", "DISTINCT_BY expects an array"),
        ("LENGTH(UNIQUE(@rows, 1))", "UNIQUE requires"),
        ("COUNT(SORTED_UNIQUE(1))", "SORTED_UNIQUE: first argument"),
        ("COUNT(DISTINCT_BY(TAKE(@rows, 0), 42))", "DISTINCT_BY: second argument"),
        ("LENGTH(DISTINCT_BY(@rows, missing))", "missing"),
        ("COUNT(SORTED_UNIQUE(MAP(@rows, x -> ASSERT(x < 3, 'late map'))))", "late map"),
        ("COUNT(DISTINCT_BY(FILTER(@rows, x -> ASSERT(x < 3, 'late filter')), x -> ASSERT(false, 'key')))", "late filter"),
    ] {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&q).unwrap_err().to_string();
        assert!(err.contains(message), "{expr}: {err}");
    }
    assert_eq!(
        run(
            &exec,
            "TRY(COUNT(DISTINCT_BY(@rows, x -> ASSERT(x < 3))), 42)"
        ),
        json!(42)
    );
}
