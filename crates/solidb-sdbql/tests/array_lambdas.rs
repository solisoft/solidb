use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

fn action(i: usize) -> Value {
    json!({"id":i, "status":(["open","pending","late","closed"][i%4]),
        "scope":format!("xl20-P{:06}",i+1), "work":{"hours":i%10}})
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8, 42260] {
        let rows = Value::Array((0..n).map(action).collect());
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("rows".into(), rows),
                ("last".into(), json!(n - 1)),
                ("open".into(), json!("open")),
            ]
            .into(),
        );
        println!("{n} bound documents");
        for (expr, expected) in [
            ("FIND(@rows, r -> r.id == 0)", action(0)),
            ("FIND_INDEX(@rows, r -> r.id == @last)", json!(n - 1)),
            ("EVERY(@rows, r -> r.status)", json!(true)),
            (
                "COUNT(@rows |> FILTER(r -> r.work.hours >= 5))",
                json!((0..n).filter(|i| i % 10 >= 5).count()),
            ),
            (
                "LENGTH(FILTER(@rows, r -> r.status == @open))",
                json!(n / 4),
            ),
            ("LENGTH(MAP(@rows, r -> r.scope))", json!(n)),
            (
                "@rows |> DROP_WHILE(r -> r.id < 1) |> COUNT()",
                json!(n - 1),
            ),
            (
                "COUNT(FILTER_MAP(@rows, r -> r.status == @open, r -> r.scope))",
                json!(n / 4),
            ),
            ("LENGTH(TAKE_WHILE(@rows, r -> r.id < @last))", json!(n - 1)),
            ("MAP(@rows, r -> r.id)", json!((0..n).collect::<Vec<_>>())),
            (
                "FILTER_MAP(@rows, r -> r.status == @open, r -> r.id)",
                json!((0..n).step_by(4).collect::<Vec<_>>()),
            ),
        ] {
            let parsed = parse(&format!("RETURN {expr}")).unwrap();
            let run = || {
                let result = exec.execute(&parsed).unwrap();
                assert!(
                    result.as_slice() == std::slice::from_ref(&expected),
                    "{expr}"
                );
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

fn run(exec: &QueryExecutor<'_>, expression: &str) -> Value {
    let q = parse(&format!("RETURN {expression}")).unwrap_or_else(|e| panic!("{expression}: {e}"));
    exec.execute(&q).unwrap().pop().unwrap()
}

#[test]
fn filters_and_maps_match_owned_arrays_and_materialized_lengths() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for rows in [
        json!([]),
        json!([null, {}, false]),
        json!([{"k":true,"v":[1,[2]]}, {"k":1,"v":[]},null,{"k":false,"v":2},{"k":"x"}]),
        json!([{"k":true,"v":1},{"k":true,"v":[2,3]}]),
    ] {
        let exec = QueryExecutor::with_bind_vars(&engine, [("rows".into(), rows)].into());
        for (f, lambda) in [
            ("FILTER", "r -> r.k"),
            ("FILTER", "r -> r.k != null"),
            ("MAP", "r -> r.v"),
            ("MAP", "r -> r"),
            ("MAP", "r -> r.k == 1"),
            ("FLAT_MAP", "r -> r.v"),
            ("FLAT_MAP", "r -> [r.v, r.k]"),
            ("FILTER_MAP", "r -> r.k, r -> r.v"),
            ("FILTER_MAP", "r -> r.k != null, r -> r.k == 1"),
            ("TAKE_WHILE", "r -> r.k"),
            ("DROP_WHILE", "r -> r.k"),
        ] {
            let expected = run(&exec, &format!("{f}(SLICE(@rows, 0), {lambda})"));
            let count = json!(expected.as_array().unwrap().len());
            let mut cases = vec![format!("{f}(@rows, {lambda})")];
            if f != "FILTER_MAP" {
                cases.push(format!("@rows |> {f}({lambda})"));
            }
            for expr in cases {
                assert_eq!(run(&exec, &expr), expected, "{expr}");
                for outer in ["LENGTH", "COUNT"] {
                    assert_eq!(
                        run(&exec, &format!("{expr} |> {outer}()")),
                        count,
                        "{expr} |> {outer}()"
                    );
                    assert_eq!(
                        run(&exec, &format!("{outer}({expr})")),
                        count,
                        "{outer}({expr})"
                    );
                }
            }
        }
    }
}

#[test]
fn predicates_stop_at_the_deciding_row() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(&engine, [("a".into(), json!([1, 2, 3]))].into());
    for (f, test, expected) in [
        ("FIND", "x == 2", json!(2)),
        ("FIND_FIRST", "x == 2", json!(2)),
        ("FIND_INDEX", "x == 2", json!(1)),
        ("SOME", "x == 2", json!(true)),
        ("ANY", "x == 2", json!(true)),
        ("NONE", "x == 2", json!(false)),
        ("ALL", "x < 2", json!(false)),
        ("EVERY", "x < 2", json!(false)),
        ("TAKE_WHILE", "x < 2", json!([1])),
        ("DROP_WHILE", "x < 2", json!([2, 3])),
    ] {
        let body = format!("x == 3 ? ASSERT(false, 'too late') : ({test})");
        let direct = if f == "ANY" {
            format!("ANY x IN @a SATISFIES {body}")
        } else {
            format!("{f}(@a, x -> {body})")
        };
        for expr in [direct, format!("@a |> {f}(x -> {body})")] {
            assert_eq!(run(&exec, &expr), expected, "{expr}");
            if let Some(array) = expected.as_array() {
                assert_eq!(
                    run(&exec, &format!("COUNT({expr})")),
                    json!(array.len()),
                    "{expr}"
                );
            }
        }
    }
    for (f, empty, miss) in [
        ("FIND", json!(null), json!(null)),
        ("FIND_INDEX", json!(-1), json!(-1)),
        ("ALL", json!(true), json!(false)),
        ("SOME", json!(false), json!(false)),
        ("NONE", json!(true), json!(true)),
    ] {
        assert_eq!(run(&exec, &format!("{f}([], x -> missing)")), empty);
        assert_eq!(run(&exec, &format!("{f}(@a, x -> x == 9)")), miss);
    }
}

#[test]
fn lengths_preserve_predicate_and_mapper_errors_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("a".into(), json!([1, 2, 3])), ("nil".into(), Value::Null)].into(),
    );
    for (expr, message) in [
        ("LENGTH(MAP(@a, x -> ASSERT(x < 3, 'late failure')))", "late failure"),
        ("COUNT(@a |> FILTER(x -> ASSERT(x < 2, 'predicate')))", "predicate"),
        ("LENGTH(FILTER_MAP(@a, x -> ASSERT(x < 2, 'later'), x -> ASSERT(false, 'mapper first')))", "mapper first"),
        ("COUNT(FLAT_MAP(@a, x -> missing))", "missing"),
        ("LENGTH(MAP(@a, (x, y) -> y))", "Variable 'y' not found"),
        ("LENGTH(FILTER_MAP(@a, x -> x))", "FILTER_MAP requires an array"),
        ("LENGTH(MAP(@nil, x -> x))", "MAP expects an array"),
        ("EVERY(@a, x -> ASSERT(x < 3, 'last row'))", "last row"),
    ] {
        let query = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&query).unwrap_err().to_string();
        assert!(err.contains(message),"{expr}: {err}");
    }
    assert_eq!(
        run(&exec, "COUNT(FILTER_MAP(@a, x -> x == 0, x -> missing))"),
        json!(0)
    );
    assert_eq!(
        run(&exec, "LENGTH(TRY(MAP(@a, x -> missing), [0]))"),
        json!(1)
    );
    assert_eq!(run(&exec, "LENGTH(FIND(@a, x -> x == 2))"), json!(1));
}

#[test]
fn nested_reads_keep_literal_keys_and_resolve_each_capture() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let rows =
        json!([{"work.hours":9,"work":{"hours":2}},null,{"work":true},{},{"work":{"hours":5}}]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("input".into(), json!({"rows":rows})),
            ("one".into(), json!(1)),
        ]
        .into(),
    );
    assert_eq!(
        run(&exec, "MAP(@input.rows, r -> r.work.hours)"),
        json!([2, null, null, null, 5])
    );
    assert_eq!(
        run(&exec, "MAP(@input.rows, r -> r?.work?.hours)"),
        json!([2, null, null, null, 5])
    );
    assert_eq!(
        run(&exec, r#"MAP(@input.rows, r -> r["work.hours"])"#),
        json!([9, null, null, null, 5])
    );
    assert_eq!(
        run(&exec, "SUM_BY(@input.rows, r -> r.work.hours)"),
        json!(7)
    );
    assert_eq!(
        run(
            &exec,
            "FILTER_MAP(@input.rows, r -> r.work.hours > @one, r -> r.work.hours + 1)"
        ),
        json!([3, 6])
    );
    let q = parse("FOR k IN [1, 2, 5] RETURN COUNT(FILTER(@input.rows, r -> r.work.hours > k))")
        .unwrap();
    assert_eq!(exec.execute(&q).unwrap(), [json!(2), json!(1), json!(0)]);
}

#[test]
fn captured_arrays_and_shadowed_parameters_keep_their_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(&engine, [("rows".into(), json!([1, 2, 3]))].into());
    let q = parse(
        "LET x = 30 FOR n IN [1,2,3] LET allowed = [n,x]
        RETURN [FILTER(@rows, x -> x IN allowed), x, allowed, MAP(@rows, y -> y + x)]",
    )
    .unwrap();
    assert_eq!(
        exec.execute(&q).unwrap(),
        (1..=3)
            .map(|n| json!([[n], 30, [n, 30], [31, 32, 33]]))
            .collect::<Vec<_>>()
    );
}
