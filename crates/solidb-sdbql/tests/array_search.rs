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

fn scope(i: usize) -> Value {
    json!(format!("xl20-P{:06}", i + 1))
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8, 42_260] {
        let ids = (0..n).map(scope).collect::<Vec<_>>();
        let rows = Value::Array(ids.iter().map(|id| json!({"id":id})).collect());
        let keys = [scope(0), scope(n / 2), scope(n - 1), json!("missing")];
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("ids".into(), Value::Array(ids)),
                (
                    "keys".into(),
                    Value::Array(keys.into_iter().cycle().take(64).collect()),
                ),
                ("rows".into(), rows),
                ("first".into(), scope(0)),
                ("last".into(), scope(n - 1)),
            ]
            .into(),
        );
        println!("{n} bound IDs");
        for (expr, positions) in [
            ("INDEX_OF(@ids, k)", true),
            ("POSITION(@ids, k, true)", true),
            ("CONTAINS(@ids, k)", false),
            ("POSITION(@ids, k)", false),
            ("k IN @ids", false),
        ] {
            let query = parse(&format!("FOR k IN @keys RETURN {expr}")).unwrap();
            let expected = if positions {
                [json!(0), json!(n / 2), json!(n - 1), json!(-1)]
            } else {
                [json!(true), json!(true), json!(true), json!(false)]
            };
            let expected = expected.into_iter().cycle().take(64).collect::<Vec<_>>();
            measure(expr, || assert_eq!(exec.execute(&query).unwrap(), expected));
        }
        for (expr, expected) in [
            ("INDEX_OF(@ids, @first)", json!(0)),
            ("INDEX_OF(@ids, @last)", json!(n - 1)),
            ("POSITION(MAP(@rows, r -> r.id), @first, true)", json!(0)),
            (
                "@rows |> MAP(r -> r.id) |> CONTAINS_ARRAY(@last)",
                json!(true),
            ),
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

#[test]
#[ignore = "large stored scan, run separately with --exact stored_rows"]
fn stored_rows() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let ids = (0..42_260).map(scope).collect::<Vec<_>>();
    for start in (0..408_000).step_by(4_000) {
        c.insert_batch(
            (start..start + 4_000)
                .map(|i| {
                    let key = if i % 4 == 3 {
                        json!("missing")
                    } else {
                        ids[i % ids.len()].clone()
                    };
                    json!({"scope":key})
                })
                .collect(),
        )
        .unwrap();
    }
    let exec = QueryExecutor::with_database_and_bind_vars(
        &engine,
        "xl".into(),
        [("ids".into(), Value::Array(ids))].into(),
    );
    for filter in [
        "INDEX_OF(@ids, d.scope) >= 0",
        "CONTAINS(@ids, d.scope)",
        "d.scope IN @ids",
    ] {
        let query = parse(&format!(
            "FOR d IN actions FILTER {filter} COLLECT WITH COUNT INTO n RETURN n"
        ))
        .unwrap();
        measure(filter, || {
            assert_eq!(exec.execute(&query).unwrap(), [json!(306_000)])
        });
    }
}

fn run(exec: &QueryExecutor<'_>, query: &str) -> Vec<Value> {
    let q = parse(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    exec.execute(&q).unwrap_or_else(|e| panic!("{query}: {e}"))
}

#[test]
fn first_match_survives_indexing_and_numeric_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let n = 1u64 << 53;
    // The float compares equal to both distinct integers. Searching for
    // n must skip the first integer and stop at the float before n itself.
    let mut ids = vec![
        json!(n + 1),
        json!(n as f64),
        json!(n),
        json!("dup"),
        json!(null),
        json!(false),
        json!(-0.0),
        json!([1.0]),
        json!({"a": 1.0}),
        json!({"x":n+1}),
        json!({"x":n as f64}),
        json!({"x":n}),
    ];
    ids.extend(ids.clone());
    ids.extend(vec![json!("dup"); 128]);
    let keys =
        json!([n, n+1, n as f64, "dup", null, false, 0, [1], {"a":1}, {"x":n}, "missing", "0"]);
    let expected = [1, 0, 0, 3, 4, 5, 6, 7, 8, 10, -1, -1];
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("ids".into(), Value::Array(ids)), ("keys".into(), keys)].into(),
    );
    for expr in ["@ids", "list"] {
        let q = format!("LET list = @ids FOR round IN 1..3 FOR k IN @keys RETURN [
            INDEX_OF({expr}, k), POSITION({expr}, k, true), POSITION({expr}, k, 'yes'),
            {expr} |> INDEX_OF(k), {expr} |> POSITION(k, 1),
            POSITION({expr}, k, 0), CONTAINS_ARRAY({expr}, k), CONTAINS({expr}, k, true), k IN {expr}
        ]");
        let results = run(&exec, &q);
        assert_eq!(results.len(), expected.len() * 3);
        for (row, i) in results.into_iter().zip(expected.into_iter().cycle()) {
            let yes = i != -1;
            assert_eq!(row, json!([i, i, i, i, i, yes, yes, yes, yes]));
        }
    }
}

#[test]
fn binding_paths_and_rebound_lists_keep_their_own_positions() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let mut a = vec![json!(0); 32];
    let mut b = a.clone();
    a[6] = json!("x");
    a[17] = json!("x");
    b[29] = json!("x");
    let policy = json!({"a":a,"b":b});
    let exec = QueryExecutor::with_bind_vars(&engine, [("p".into(), policy)].into());
    for lookup in ["@p[g]", "policy[g]", "list", "(@p[g] |> DROP(0))"] {
        let q = format!(
            "LET policy = @p FOR i IN 1..12 FOR g IN ['a','b']
            LET list = policy[g] RETURN [
                INDEX_OF({lookup}, 'x'), POSITION({lookup}, 'x', true),
                CONTAINS({lookup}, 'x'), CONTAINS_ARRAY({lookup}, 'absent')
            ]"
        );
        let expected = [json!([6, 6, true, false]), json!([29, 29, true, false])];
        for _ in 0..2 {
            assert_eq!(
                run(&exec, &q),
                expected
                    .iter()
                    .cloned()
                    .cycle()
                    .take(24)
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn pipeline_positions_are_relative_to_the_surviving_values() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows = json!([{"id":"x"},{"keep":true,"id":2},{"keep":true},
        {"keep":true,"id":"x"},{"keep":true,"id":"x"},{"keep":true,"id":1.0}]);
    let exec = QueryExecutor::with_bind_vars(&engine, [("rows".into(), rows)].into());
    for source in [
        "MAP(FILTER(@rows, r -> r.keep), r -> r.id)",
        "FILTER_MAP(@rows, r -> r.keep, r -> r.id)",
        "@rows |> DROP(1) |> MAP(r -> r.id)",
    ] {
        let q = format!(
            "FOR k IN ['x', null, 1, '1'] RETURN [
            INDEX_OF({source}, k), POSITION({source}, k, 1),
            {source} |> POSITION(k, true), CONTAINS({source}, k),
            {source} |> CONTAINS_ARRAY(k), {source} |> SKIP(1) |> INDEX_OF(k)
        ]"
        );
        assert_eq!(
            run(&exec, &q),
            [
                json!([2, 2, 2, true, true, 1]),
                json!([1, 1, 1, true, true, 0]),
                json!([4, 4, 4, true, true, 3]),
                json!([-1, -1, -1, false, false, -1])
            ]
        );
    }
}

#[test]
fn overloads_and_argument_order_match_value_calls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("a".into(), json!([1, 2, 3])),
            ("text".into(), json!("éab")),
            ("nil".into(), Value::Null),
        ]
        .into(),
    );
    let q = "RETURN [CONTAINS(@text, 'a', true), @text |> CONTAINS('é'),
        CONTAINS(@a, 2, true), CONTAINS_ARRAY(@a, 1, 0, 0), CONTAINS(@nil, 2),
        CONTAINS_ARRAY(@nil, null), POSITION(@a, 3, ''), POSITION(@a, 3, null),
        INDEX_OF([], 1), POSITION([], null, 1), POSITION(@a, 2, 1), CONTAINS(@a, null)]";
    assert_eq!(
        run(&exec, q),
        [json!([
            1, true, true, true, null, null, true, true, -1, -1, 1, false
        ])]
    );
    let q = "FOR s IN ['a','é','x'] RETURN CONTAINS(@text, s)";
    assert_eq!(run(&exec, q), [json!(true), json!(true), json!(false)]);
    let errors = [
        (
            "INDEX_OF(MAP(@a, x -> ASSERT(x < 3, 'late')), true)",
            "late",
        ),
        (
            "CONTAINS(FILTER(@a, x -> ASSERT(x < 3, 'source')), ASSERT(false, 'key'))",
            "source",
        ),
        (
            "POSITION(@a, ASSERT(false, 'needle'), ASSERT(false, 'flag'))",
            "needle",
        ),
        ("@a |> POSITION(1, ASSERT(false, 'flag'))", "flag"),
        ("CONTAINS_ARRAY(@a, 1, ASSERT(false, 'extra'))", "extra"),
        ("CONTAINS(@a, 1, @missing)", "missing"),
        (
            "POSITION(@nil, 1)",
            "POSITION: first argument must be an array",
        ),
        (
            "INDEX_OF(@nil, 1)",
            "INDEX_OF: first argument must be an array",
        ),
        ("INDEX_OF(@a, 1, true)", "INDEX_OF requires 2 arguments"),
        (
            "POSITION(@a, 1, true, true)",
            "POSITION requires 2-3 arguments",
        ),
        (
            "CONTAINS_ARRAY(@text, 'a')",
            "CONTAINS: first argument must be an array",
        ),
    ];
    for (expr, message) in errors {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&q).unwrap_err().to_string();
        assert!(err.contains(message), "{expr}: {err}");
    }
}

#[test]
fn only_presence_checks_can_become_membership() {
    use solidb_sdbql::sdbql::{BinaryOperator, Expression};
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("ids".into(), json!([0, 2, 2, null])),
            ("flag".into(), json!(true)),
        ]
        .into(),
    );
    let rows = "FOR k IN [0,2,null,5] RETURN";
    let present = [json!(true), json!(true), json!(true), json!(false)];
    let absent = [json!(false), json!(false), json!(false), json!(true)];
    for call in [
        "INDEX_OF(@ids, k)",
        "POSITION(@ids, k, true)",
        "POSITION(@ids, k, 'yes')",
    ] {
        for (expr, op, expected) in [
            ("p >= 0", BinaryOperator::In, &present),
            ("0 <= p", BinaryOperator::In, &present),
            ("p > -1", BinaryOperator::In, &present),
            ("-1 < p", BinaryOperator::In, &present),
            ("p != -1", BinaryOperator::In, &present),
            ("-1 != p", BinaryOperator::In, &present),
            ("p < 0", BinaryOperator::NotIn, &absent),
            ("0 > p", BinaryOperator::NotIn, &absent),
            ("p <= -1", BinaryOperator::NotIn, &absent),
            ("-1 >= p", BinaryOperator::NotIn, &absent),
            ("p == -1", BinaryOperator::NotIn, &absent),
            ("-1 == p", BinaryOperator::NotIn, &absent),
        ] {
            let text = format!("{rows} {}", expr.replace('p', call));
            let mut query = parse(&text).unwrap();
            assert_eq!(exec.execute(&query).unwrap(), *expected, "{text}");
            exec.fold_for_plan(&mut query).unwrap();
            let expr = &query.return_clause.as_ref().unwrap().expression;
            assert!(
                matches!(expr, Expression::BinaryOp { op: actual, .. } if actual == &op),
                "{text}: {expr:?}"
            );
        }
    }
    for (expr, expected) in [
        ("INDEX_OF(@ids,k) > 0", json!([false, true, true, false])),
        ("INDEX_OF(@ids,k) == 0", json!([true, false, false, false])),
        ("INDEX_OF(@ids,k) >= -1", json!([true, true, true, true])),
        (
            "POSITION(@ids,k,false) >= 0",
            json!([false, false, false, false]),
        ),
        ("POSITION(@ids,k,@flag)", json!([0, 1, 3, -1])),
        ("POSITION(@ids,k,k)", json!([true, 1, true, -1])),
    ] {
        let q = format!("{rows} {expr}");
        assert_eq!(Value::Array(run(&exec, &q)), expected, "{q}");
    }
}

#[test]
fn a_reused_plan_checks_the_actual_array_before_rewriting() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let contains = parse("FOR s IN ['ab','a','z'] RETURN CONTAINS(@input, s)").unwrap();
    let index = parse("FOR s IN ['ab','a','z'] RETURN INDEX_OF(@input, s) >= 0").unwrap();
    for (input, expected) in [
        (json!(["ab"]), json!([true, false, false])),
        (json!("abc"), json!([true, true, false])),
        (Value::Null, json!([null, null, null])),
        (json!(["z"]), json!([false, false, true])),
    ] {
        let array = input.is_array();
        let exec = QueryExecutor::with_bind_vars(&engine, [("input".into(), input)].into());
        assert_eq!(Value::Array(exec.execute(&contains).unwrap()), expected);
        if array {
            assert_eq!(Value::Array(exec.execute(&index).unwrap()), expected);
        } else {
            assert!(exec
                .execute(&index)
                .unwrap_err()
                .to_string()
                .contains("INDEX_OF: first argument"));
        }
    }
    let missing = QueryExecutor::new(&engine);
    for query in [contains, index] {
        assert!(missing
            .execute(&query)
            .unwrap_err()
            .to_string()
            .contains("@input"));
    }
}

/// Keep both control binaries on the same workload. The main timing
/// harness performs many more allocations in the baseline build.
#[test]
#[ignore = "timing, membership only"]
fn membership_controls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let n = 42_260;
    let ids = (0..n).map(scope).collect::<Vec<_>>();
    let reverse = ids.iter().rev().cloned().collect();
    let keys = [scope(0), scope(n / 2), scope(n - 1), json!("missing")];
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("ids".into(), Value::Array(ids)),
            ("rev".into(), Value::Array(reverse)),
            (
                "keys".into(),
                Value::Array(keys.into_iter().cycle().take(64).collect()),
            ),
        ]
        .into(),
    );
    let matches = [json!(true), json!(true), json!(true), json!(false)]
        .into_iter()
        .cycle()
        .take(64)
        .collect::<Vec<_>>();
    for text in [
        "FOR k IN @keys RETURN k IN @ids",
        "FOR k IN @keys RETURN POSITION(@ids, k)",
        "RETURN @rev ALL IN @ids",
        "RETURN LENGTH(MINUS(@rev, @ids)) == 0",
    ] {
        let q = parse(text).unwrap();
        let expected = if text.starts_with("FOR") {
            matches.as_slice()
        } else {
            &[json!(true)]
        };
        measure(text, || assert_eq!(exec.execute(&q).unwrap(), expected));
    }
}
