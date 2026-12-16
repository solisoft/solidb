use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8usize, 42260] {
        let rows = Value::Array(
            (0..n)
                .map(|i| {
                    json!({
                        "id":i, "status":(["open","pending","late","closed"][i%4]),
                        "scope":format!("xl20-P{:06}",i+1), "work":{"hours":i%10}
                    })
                })
                .collect(),
        );
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [("rows".into(), rows), ("open".into(), json!("open"))].into(),
        );
        let open = (0..n).step_by(4);
        let hours = open.clone().map(|i| i % 10).sum::<usize>();
        println!("{n} bound documents");
        let cases = [
            (
                "MAP(FILTER(@rows, r -> r.status == @open), r -> r.id)",
                json!(open.clone().collect::<Vec<_>>()),
            ),
            (
                "@rows |> FILTER(r -> r.status == @open) |> MAP(r -> r.work.hours) |> SUM()",
                json!(hours),
            ),
            (
                "SUM(MAP(@rows, r -> r.work.hours))",
                json!((0..n).map(|i| i % 10).sum::<usize>()),
            ),
            ("COUNT_DISTINCT(MAP(@rows, r -> r.scope))", json!(n)),
            (
                "COUNT(FILTER(MAP(@rows, r -> r.work.hours), h -> h >= 5))",
                json!((0..n).filter(|i| i % 10 >= 5).count()),
            ),
            (
                "FIND_INDEX(FILTER(@rows, r -> r.status == @open), r -> r.id == 4)",
                json!(1),
            ),
            (
                "@rows |> FILTER(r -> r.status == @open) |> FILTER(r -> r.work.hours >= 5) |> COUNT()",
                json!(open.filter(|i| i % 10 >= 5).count()),
            ),
            ("MAX(MAP(@rows, r -> r.scope))", json!(format!("xl20-P{n:06}"))),
            ("LENGTH(FILTER(@rows, r -> r.status == @open))", json!(n / 4)),
        ];
        for (expr, expected) in cases {
            let query = parse(&format!("RETURN {expr}")).unwrap();
            let run = || {
                let got = exec.execute(&query).unwrap();
                assert!(got.as_slice() == std::slice::from_ref(&expected), "{expr}");
            };
            run();
            let mut times = Vec::with_capacity(21);
            for _ in 0..21 {
                let start = Instant::now();
                run();
                times.push(start.elapsed());
            }
            times.sort();
            println!("{expr} {:?} {:?}", times[10], times[19]);
        }
    }
}

fn run(exec: &QueryExecutor<'_>, query: &str) -> Value {
    let q = parse(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    let mut result = exec.execute(&q).unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(result.len(), 1, "{query}");
    result.pop().unwrap()
}

#[test]
fn folds_match_materialized_arrays_including_numeric_representations() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let big = 9007199254740992_u64;
    for values in [
        json!([]),
        json!([null, null]),
        json!([-0.0]),
        json!([1.0, 1, 1.0]),
        json!([1.0e16, 1.0, -1.0e16, null]),
        json!([big,big as f64,big+1,{"n":big},{"n":big+1},{"n":big as f64}]),
        json!([0, -0.0, 1.5, 2, "2", true, false, [1], [1.0], {}, null]),
    ] {
        let rows = Value::Array(
            values
                .as_array()
                .unwrap()
                .iter()
                .map(|x| json!({"keep":true,"v":x}))
                .collect(),
        );
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [("rows".into(), rows), ("values".into(), values)].into(),
        );
        for fold in [
            "MIN",
            "MAX",
            "MINIMUM",
            "MAXIMUM",
            "SUM",
            "PRODUCT",
            "AVG",
            "AVERAGE",
            "COUNT_DISTINCT",
            "COUNT_UNIQUE",
            "UNIQUE_COUNT",
        ] {
            let expected = run(&exec, &format!("RETURN {fold}(@values)")).to_string();
            for q in [
                format!("RETURN {fold}(MAP(@rows, r -> r.v))"),
                format!("RETURN {fold}(FILTER_MAP(@rows, r -> r.keep, r -> r.v))"),
                format!("RETURN @rows |> FILTER(r -> r.keep) |> MAP(r -> r.v) |> {fold}()"),
            ] {
                assert_eq!(run(&exec, &q).to_string(), expected, "{q}");
            }
        }
    }
}

#[test]
fn comparisons_and_consumers_use_the_filtered_order() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows = json!([{"id":0,"k":2},{"id":1,"k":2.0},{"id":2},{"id":3,"k":"2"},
        {"id":4,"k":false},{"id":5,"k":[2]},{"id":6,"k":1},{"id":7,"k":null}]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("rows".into(), rows), ("key".into(), json!(2))].into(),
    );
    for op in ["==", "!=", ">=", ">", "<=", "<"] {
        let filter = format!("FILTER(@rows, r -> r.k {op} @key)");
        for outer in [
            "MAP(SOURCE, r -> r.id)",
            "FIND(SOURCE, r -> r.id >= 1)",
            "FIND_INDEX(SOURCE, r -> r.id == 1)",
            "EVERY(SOURCE, r -> r.id > 0)",
            "SOME(SOURCE, r -> r.id == 4)",
            "NONE(SOURCE, r -> r.id == 4)",
            "FILTER_MAP(SOURCE, r -> r.id >= 1, r -> r.id + 3)",
            "TAKE_WHILE(SOURCE, r -> r.id < 3)",
            "DROP_WHILE(SOURCE, r -> r.id < 3)",
            "LENGTH(MAP(SOURCE, r -> r.k))",
            "COUNT(FILTER(SOURCE, r -> r.id >= 2))",
            "LENGTH(DROP_WHILE(SOURCE, r -> r.id < 2))",
            "FLAT_MAP(SOURCE, r -> r.k)",
        ] {
            let expected = run(
                &exec,
                &format!(
                    "LET tmp = {filter} RETURN {}",
                    outer.replace("SOURCE", "tmp")
                ),
            );
            let query = format!("RETURN {}", outer.replace("SOURCE", &filter));
            assert_eq!(run(&exec, &query), expected, "{query}");
        }
    }
}

#[test]
fn stateful_steps_reset_and_keep_path_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows =
        json!([{"k":{"v":1},"k.v":7},{"k":{"v":2}},{"k":{"v":1}},{"k":{"v":4}},{"k":{"v":2}}]);
    let exec = QueryExecutor::with_bind_vars(&engine, [("x".into(), json!({"rows":rows}))].into());
    let seq = "@x.rows |> MAP(r -> r?.k.v) |> DROP_WHILE(n -> n < 2) |> TAKE_WHILE(n -> n < 4)";
    assert_eq!(
        run(&exec, &format!("RETURN {seq} |> MAP(n -> n)")),
        json!([2, 1])
    );
    assert_eq!(run(&exec, &format!("RETURN {seq} |> COUNT()")), json!(2));
    assert_eq!(run(&exec, &format!("RETURN SUM({seq})")), json!(3));
    assert_eq!(
        run(&exec, r#"RETURN MAX(MAP(@x.rows, r -> r["k.v"]))"#),
        json!(7)
    );
    let q = parse("FOR k IN [1,2,4] RETURN SUM(MAP(FILTER(@x.rows, r -> r.k.v >= k), x -> x.k.v))")
        .unwrap();
    assert_eq!(exec.execute(&q).unwrap(), [json!(10), json!(8), json!(4)]);
}

#[test]
fn early_consumers_cannot_hide_or_reorder_upstream_errors() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("a".into(), json!([1, 2, 3])), ("nil".into(), Value::Null)].into(),
    );
    let cases = [
        ("FIND(FILTER(@a, x -> ASSERT(x < 3,'upstream')), y -> y == 1)", "upstream"),
        (
            "MAP(FILTER(@a, x -> ASSERT(x < 3,'last predicate')), y -> ASSERT(false,'first mapper'))",
            "last predicate",
        ),
        (
            "@a |> MAP(x -> ASSERT(x < 3,'last map')) |> TAKE_WHILE(y -> false) |> COUNT()",
            "last map",
        ),
        ("SUM(MAP(@a, x -> missing))", "missing"),
        ("COUNT(FILTER(@a, x -> x == @missing))", "missing"),
        ("SUM(MAP(@nil, x -> x))", "MAP expects an array"),
        ("COUNT(FILTER_MAP(@a, x -> x))", "FILTER_MAP requires an array"),
        ("FIND(MAP(@a, x -> x), x -> ASSERT(false,'final'))", "final"),
    ];
    for (expr, message) in cases {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&q).unwrap_err().to_string();
        assert!(err.contains(message), "{expr}: {err}");
    }
    assert_eq!(
        run(
            &exec,
            "RETURN SUM(MAP(FILTER(@a, x -> x > 9), y -> missing))"
        ),
        json!(0)
    );
    assert_eq!(
        run(&exec, "RETURN TRY(SUM(MAP(@a, x -> ASSERT(x != 3))), 42)"),
        json!(42)
    );
}
