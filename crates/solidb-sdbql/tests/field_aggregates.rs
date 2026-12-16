use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

fn measure(exec: &QueryExecutor<'_>, query: &str, expected: Value) {
    let parsed = parse(query).unwrap();
    let run = || {
        assert_eq!(
            exec.execute(&parsed).unwrap(),
            std::slice::from_ref(&expected),
            "{query}"
        )
    };
    run();
    let mut times = Vec::with_capacity(21);
    for _ in 0..21 {
        let start = Instant::now();
        run();
        times.push(start.elapsed());
    }
    times.sort();
    println!("{query} {:?} {:?}", times[10], times[19]);
}

fn action(i: usize) -> Value {
    json!({"id":i, "status":(["open","pending","late","closed"][i%4]),
        "scope":format!("xl20-P{:06}",i%42260+1), "work":{"hours":i%10}})
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn array_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8, 42260] {
        let rows = Value::Array((0..n).map(action).collect());
        let ids = Value::Array(
            (0..n)
                .map(|i| json!(format!("xl20-P{:06}", i + 1)))
                .collect(),
        );
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [("rows".into(), rows), ("ids".into(), ids)].into(),
        );
        let counts = json!({"open":n/4,"pending":n/4,"late":n/4,"closed":n/4});
        println!("{n} bound documents");
        measure(&exec, "RETURN COUNT_DISTINCT(@ids)", json!(n));
        measure(&exec, "RETURN LENGTH(UNIQUE(@ids))", json!(n));
        measure(
            &exec,
            "RETURN SUM_BY(@rows, 'work.hours')",
            json!((0..n).map(|i| i % 10).sum::<usize>()),
        );
        measure(&exec, "RETURN COUNT_BY(@rows, 'status')", counts.clone());
        measure(&exec, "RETURN COUNT_BY(@rows, r -> r.status)", counts);
        measure(&exec, "RETURN COUNT_DISTINCT_BY(@rows, 'scope')", json!(n));
        measure(
            &exec,
            "RETURN DISTINCT_BY(@rows, 'status')",
            Value::Array((0..4).map(action).collect()),
        );
        measure(
            &exec,
            "RETURN MAX_BY(@rows, 'work.hours')",
            action(9.min(n - 1)),
        );
        measure(
            &exec,
            "RETURN KEY_BY(@rows, 'status')",
            json!({"open":action(n-4),"pending":action(n-3),"late":action(n-2),"closed":action(n-1)}),
        );
    }
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn stored_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    for first in (0..408000).step_by(2000) {
        c.insert_batch((first..first + 2000).map(action).collect())
            .unwrap();
    }
    let exec = QueryExecutor::with_database(&engine, "xl".into()).with_typed_collect(true);
    measure(
        &exec,
        "FOR d IN actions COLLECT AGGREGATE n = COUNT_DISTINCT(d.status) RETURN n",
        json!(4),
    );
    measure(
        &exec,
        "FOR d IN actions COLLECT AGGREGATE n = COUNT_DISTINCT(d.scope) RETURN n",
        json!(42260),
    );
    measure(
        &exec,
        "RETURN (FOR d IN actions COLLECT s = d.status
                 AGGREGATE n = COUNT(), h = SUM(d.work.hours), scopes = COUNT_DISTINCT(d.scope)
                 SORT s RETURN [s,n,h,scopes])",
        json!([
            ["closed", 102000, 510000, 10565],
            ["late", 102000, 408000, 10565],
            ["open", 102000, 408000, 10565],
            ["pending", 102000, 510000, 10565]
        ]),
    );
}

fn check(exec: &QueryExecutor<'_>, query: &str, expected: Value) {
    let result = exec.execute(&parse(query).unwrap()).unwrap();
    assert_eq!(result, [expected], "{query}");
}

#[test]
fn field_folds_keep_nulls_ties_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows = json!([{"id":0},{"id":1,"k":2},{"id":2,"k":null},{"id":3,"k":1},
        {"id":4,"k":2.0},{"id":5,"k":1}]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("rows".into(), rows.clone()), ("key".into(), json!("k"))].into(),
    );
    for (name, expected) in [
        ("COUNT_BY", json!({"1":2,"2":2})),
        ("KEY_BY", json!({"1":rows[5],"2":rows[4]})),
        ("MIN_BY", rows[3].clone()),
        ("MAX_BY", rows[1].clone()),
        ("SUM_BY", json!(6.0)),
        (
            "PARTITION",
            json!({"pass":[rows[1],rows[3],rows[4],rows[5]],"fail":[rows[0],rows[2]]}),
        ),
        ("DISTINCT_BY", json!([rows[0], rows[1], rows[3]])),
        ("ARRAY_UNIQUE_BY", json!([rows[0], rows[1], rows[3]])),
        ("COUNT_DISTINCT_BY", json!(3)),
    ] {
        for args in [
            "@rows, @key",
            "@rows, r -> r.k",
            "SLICE(@rows, 0), CONCAT('', @key)",
            "@rows, r -> GET(r, @key)",
        ] {
            check(&exec, &format!("RETURN {name}({args})"), expected.clone());
        }
        check(&exec, &format!("RETURN {name}(null, @key)"), Value::Null);
        check(
            &exec,
            &format!("RETURN TRY({name}(null, r -> r.k), 'bad input')"),
            json!("bad input"),
        );
    }
}

#[test]
fn paths_and_lambda_field_access_use_their_own_lookup_rules() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            (
                "rows".into(),
                json!([{"a.b":3,"a":{"b":1},"":10},{"a.b":4,"a":{"b":2},"":20}]),
            ),
            (
                "nested".into(),
                json!([{"a":[{"b":3}]},{"a":{"0":{"b":5}}},{"a":[]}]),
            ),
        ]
        .into(),
    );
    check(
        &exec,
        r#"RETURN [SUM_BY(@rows, 'a.b'), SUM_BY(@rows, v -> v["a.b"]), SUM_BY(@rows, ''), SUM_BY(@nested, '.a..0.b.')]"#,
        json!([3, 7, 30, 8]),
    );
    check(
        &exec,
        "LET extra = 10 RETURN SUM_BY(@rows, r -> r.a.b + extra)",
        json!(23),
    );
    check(
        &exec,
        "RETURN COUNT_BY([1, 1.0, '1', null, false, 'false'])",
        json!({"1":3,"false":2}),
    );
    check(
        &exec,
        "RETURN COUNT_BY([1, 1.0, '1', null, false, 'false'], r -> r)",
        json!({"1":3,"false":2}),
    );
    check(
        &exec,
        "RETURN [COUNT_BY([], 'x'), COUNT_DISTINCT_BY([], 'x'), MIN_BY([], 'x'), DISTINCT_BY([], 'x')]",
        json!([{},0,null,[]]),
    );
}

#[test]
fn distinct_counts_use_the_first_representatives_even_on_hash_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let a = 9007199254740992_u64;
    let b = a + 1;
    let f = a as f64;
    let keys = json!([a,f,"x",b,a,b,null,0,-0.0,{"v":[1]},{"v":[1.0]},false,{"v":[a]},{"v":[b]},{"v":[f]}]);
    let expected = json!([a,"x",b,null,0,{"v":[1]},false,{"v":[a]},{"v":[b]}]);
    let rows = Value::Array(
        keys.as_array()
            .unwrap()
            .iter()
            .map(|k| json!({"k":k}))
            .collect(),
    );
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("keys".into(), keys),
            ("rows".into(), rows),
            ("reverse".into(), json!([f, b, a])),
        ]
        .into(),
    );
    for expr in [
        "COUNT_DISTINCT(@keys)",
        "COUNT_UNIQUE(@keys)",
        "UNIQUE_COUNT(@keys)",
        "LENGTH(UNIQUE(@keys))",
        "COUNT(SORTED_UNIQUE(@keys))",
        "COUNT_DISTINCT_BY(@rows, 'k')",
        "COUNT_DISTINCT_BY(@rows, r -> r.k)",
    ] {
        check(&exec, &format!("RETURN {expr}"), json!(9));
    }
    check(&exec, "RETURN COUNT_DISTINCT(@reverse)", json!(1));
    check(&exec, "RETURN UNIQUE(@keys)", expected.clone());
    check(&exec, "RETURN DISTINCT_BY(@rows, 'k')[*].k", expected);
}

#[test]
fn errors_and_argument_evaluation_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("nil".into(), Value::Null), ("bad".into(), json!(1))].into(),
    );
    for (expr, message) in [
        ("COUNT_BY(@nil, @bad)", "COUNT_BY: second argument"),
        ("KEY_BY(@bad, @bad)", "KEY_BY: second argument"),
        ("MIN_BY(@bad, @bad)", "MIN_BY: the first argument"),
        (
            "COUNT_DISTINCT_BY([], @bad)",
            "DISTINCT_BY: second argument",
        ),
        ("COUNT_BY(@nil, missing)", "missing"),
        ("SUM_BY(missing1, missing2)", "missing1"),
        ("LENGTH(UNIQUE(@nil))", "UNIQUE: argument must be an array"),
        (
            "COUNT(SORTED_UNIQUE(@bad))",
            "SORTED_UNIQUE: first argument",
        ),
    ] {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&q).unwrap_err().to_string();
        assert!(err.contains(message), "{expr}: {err}");
    }
    check(
        &exec,
        "RETURN [SUM_BY(@nil, @bad), MIN_BY(@nil, @bad), LENGTH(SORTED_UNIQUE(@nil))]",
        json!([null, null, 0]),
    );
}

#[test]
fn stored_distinct_values_are_local_to_each_group() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let actions = db.get_or_create_collection("actions").unwrap();
    actions
        .insert_batch(vec![
            json!({"status":"open", "scope":"x"}),
            json!({"status":"closed", "scope":"x"}),
            json!({"status":"open", "scope":"x"}),
            json!({"status":"open", "scope":"y"}),
            json!({"status":"open", "scope":null}),
            json!({"status":"open"}),
            json!({"status":"closed", "scope":2}),
            json!({"status":"closed", "scope":2.0}),
        ])
        .unwrap();
    for typed in [true, false] {
        let exec = QueryExecutor::with_database(&engine, "xl".into()).with_typed_collect(typed);
        let q = parse(
            "FOR d IN actions COLLECT s = d.status
            AGGREGATE n = COUNT_DISTINCT(d.scope), scopes = UNIQUE(d.scope)
            SORT s RETURN [s,n,LENGTH(scopes)]",
        )
        .unwrap();
        assert_eq!(
            exec.execute(&q).unwrap(),
            [json!(["closed", 2, 2]), json!(["open", 3, 3])]
        );
    }
}
