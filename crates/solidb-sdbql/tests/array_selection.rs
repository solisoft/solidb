use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

fn action(i: usize) -> Value {
    json!({"id": i, "open": i.is_multiple_of(4),
        "scope": format!("xl20-P{:06}", i + 1), "work": {"hours": i % 10}})
}

#[test]
#[ignore = "timing, direct executor without result cache"]
fn timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for n in [8, 42_260] {
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("rows".into(), Value::Array((0..n).map(action).collect())),
                ("offset".into(), json!(n / 2)),
                ("size".into(), json!(10)),
            ]
            .into(),
        );
        let page = (0..n).step_by(4).skip(1).take(10);
        let cases = [
            ("NTH(@rows, @offset)", action(n / 2)),
            (
                "SLICE(@rows, @offset, @size)",
                Value::Array((n / 2..n).take(10).map(action).collect()),
            ),
            ("FIRST(FILTER(@rows, r -> r.open))", action(0)),
            ("LAST(FILTER(@rows, r -> r.open))", action(n - 4)),
            ("FILTER(@rows, r -> r.open)[1]", action(4)),
            (
                "SLICE(FILTER(@rows, r -> r.open), 1, @size)",
                Value::Array(page.clone().map(action).collect()),
            ),
            (
                "@rows |> FILTER(r -> r.open) |> DROP(1) |> TAKE(@size) |> MAP(r -> r.id)",
                json!(page.clone().collect::<Vec<_>>()),
            ),
            (
                "SUM(TAKE(DROP(MAP(FILTER(@rows, r -> r.open), r -> r.id), 1), @size))",
                json!(page.sum::<usize>()),
            ),
            (
                "SLICE(FILTER(@rows, r -> r.open), @offset, @size)",
                json!([]),
            ),
            ("COUNT(FILTER(@rows, r -> r.open))", json!(n / 4)),
            ("FIRST(@rows)", action(0)),
        ];
        println!("{n} bound documents");
        for (expr, expected) in cases {
            let query = parse(&format!("RETURN {expr}")).unwrap();
            let run = || {
                let got = exec.execute(&query).unwrap();
                assert!(
                    got.as_slice() == std::slice::from_ref(&expected),
                    "{expr}: {got:?}"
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

fn run(exec: &QueryExecutor<'_>, query: &str) -> Value {
    let q = parse(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    let mut result = exec.execute(&q).unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(result.len(), 1, "{query}");
    result.pop().unwrap()
}

#[test]
fn bound_and_filtered_slices_match_ordinary_calls() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let bounds = json!([
        null,
        false,
        "1",
        0,
        1,
        2.0,
        2.5,
        6,
        9,
        -1,
        -3,
        -9,
        -2.5,
        i64::MIN,
        i64::MAX,
        u64::MAX
    ]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            (
                "rows".into(),
                json!([null, {"ok":true,"v":0}, {"ok":true,"v":1.0},
                {"ok":false}, {"ok":true}, {"ok":true,"v":[1]}, {"ok":true,"v":"x"}]),
            ),
            ("bounds".into(), bounds),
        ]
        .into(),
    );
    // CALL evaluates its arguments eagerly and invokes the value builtin.
    for source in [
        "@rows",
        "MAP(@rows, r -> r.v)",
        "FILTER(@rows, r -> r.ok)",
        "FILTER_MAP(@rows, r -> r.ok, r -> r.v)",
        "FILTER(@rows, r -> r.ok == 7)",
    ] {
        for (name, args) in [
            ("SLICE", "a, b"),
            ("SLICE", "a"),
            ("TAKE", "a"),
            ("DROP", "a"),
            ("SKIP", "a"),
        ] {
            let from = if args == "a" {
                "FOR a IN @bounds"
            } else {
                "FOR a IN @bounds FOR b IN @bounds"
            };
            let query = format!(
                r#"LET rows = {source}
                RETURN ({from} RETURN [
                    CALL("{name}", rows, {args}),
                    {name}({source}, {args}),
                    {source} |> {name}({args}),
                    LENGTH({name}({source}, {args})),
                    {source} |> {name}({args}) |> COUNT()
                ])"#
            );
            let got = run(&exec, &query);
            for (i, entry) in got.as_array().unwrap().iter().enumerate() {
                let expected = &entry[0];
                assert_eq!(entry[1], *expected, "direct {query} case {i}");
                assert_eq!(entry[2], *expected, "pipe {query} case {i}");
                assert_eq!(
                    entry[3],
                    expected.as_array().unwrap().len(),
                    "{query} case {i}"
                );
                assert_eq!(entry[4], entry[3], "{query} case {i}");
            }
        }
    }
}

#[test]
fn positions_count_from_either_end_of_the_actual_result() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            (
                "rows".into(),
                json!([0, 1, 2, null, 2.0, "x", false, {}, [1], 0]),
            ),
            (
                "indices".into(),
                json!([
                    0,
                    1,
                    2,
                    3.9,
                    7,
                    9,
                    10,
                    -1,
                    -2,
                    -3.1,
                    -8,
                    -20,
                    i64::MIN,
                    i64::MAX,
                    u64::MAX
                ]),
            ),
        ]
        .into(),
    );
    for source in [
        "@rows",
        "MAP(@rows, x -> x)",
        "FILTER(@rows, x -> x != 0)",
        "FILTER(@rows, x -> x == 9)",
        "FILTER(@rows, x -> x != 0) |> MAP(x -> x) |> FILTER(x -> x != 2)",
        "DROP_WHILE(@rows, x -> x < 2)",
        "TAKE_WHILE(@rows, x -> x != null)",
        "TAKE(DROP(FILTER(@rows, x -> x != 1), 2), 4)",
        "SLICE(MAP(@rows, x -> x), 1, 6)",
    ] {
        let q = format!("LET rows = {source} RETURN [FIRST({source}), LAST({source}), rows[0], rows[-1], ({source}) |> FIRST(), ({source}) |> LAST()]");
        let ends = run(&exec, &q);
        assert_eq!(ends[0], ends[2], "{q}");
        assert_eq!(ends[1], ends[3], "{q}");
        assert_eq!(ends[4], ends[2], "{q}");
        assert_eq!(ends[5], ends[3], "{q}");
        let query = format!("LET rows = {source} RETURN (FOR i IN @indices RETURN [rows[i], NTH({source}, i), ({source})[i], ({source}) |> NTH(i)])");
        let got = run(&exec, &query);
        for (i, values) in got.as_array().unwrap().iter().enumerate() {
            for j in 1..=3 {
                assert_eq!(
                    values[j].to_string(),
                    values[0].to_string(),
                    "{query} case {i} variant {j}"
                );
            }
        }
    }
}

#[test]
fn page_boundaries_are_in_stage_order_and_reset_on_each_row() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("a".into(), json!([0, 1, 2, 3, 4, 5, 6, 7])),
            ("tail".into(), json!(-2)),
        ]
        .into(),
    );
    for (expr, expected) in [
        (
            "FILTER(TAKE(FILTER(@a, x -> x > 0), 2), x -> x != 2)",
            json!([1]),
        ),
        ("TAKE(FILTER(TAKE(@a, 4), x -> x > 2), 3)", json!([3])),
        ("SUM(TAKE(FILTER(@a, x -> x >= 2), 0))", json!(0)),
        ("COUNT(DROP(FILTER(@a, x -> x > 1), 2))", json!(4)),
        (
            "COUNT(FILTER(FILTER(@a, x -> x >= 2), x -> x < 5))",
            json!(3),
        ),
        ("LENGTH(FILTER(MAP(@a, x -> x), x -> x >= 3))", json!(5)),
        ("LAST(DROP_WHILE(TAKE(@a, 5), x -> x < 2))", json!(4)),
        (
            "MAP(SLICE(FILTER(@a, x -> x >= 1), @tail), x -> x)",
            json!([6, 7]),
        ),
        ("SLICE(FILTER(@a, x -> x > 0), @tail, -1)", json!([6])),
        ("NTH(TAKE(FILTER(@a, x -> x >= 1), 4), -2)", json!(3)),
        (
            "@a |> FILTER(x -> x > 0) |> SLICE(1, 4) |> DROP(1) |> TAKE(2) |> SUM()",
            json!(7),
        ),
        ("SLICE(@a, 1 + 1, 4 / 2)", json!([2, 3])),
        ("FILTER(@a, x -> x > 2)['0']", Value::Null),
        ("MAP(@a, x -> x)[null]", Value::Null),
        ("NTH(@a, 1, 42)", json!(1)),
        ("TAKE(null, 2)", Value::Null),
        ("SKIP(null, 1)", Value::Null),
    ] {
        assert_eq!(run(&exec, &format!("RETURN {expr}")), expected, "{expr}");
    }
    let q =
        parse("FOR n IN [3,0,1,3] RETURN SUM(TAKE(DROP(FILTER(@a, x -> x > 0), 1), n))").unwrap();
    assert_eq!(
        exec.execute(&q).unwrap(),
        [json!(9), json!(0), json!(2), json!(9)]
    );
}

#[test]
fn partial_reads_preserve_upstream_errors_and_bound_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let exec = QueryExecutor::with_bind_vars(&engine, [("a".into(), json!([1, 2, 3]))].into());
    let cases = [
        ("FIRST(MAP(@a, x -> ASSERT(x < 3, 'late map')))", "late map"),
        (
            "TAKE(FILTER(@a, x -> ASSERT(x < 3, 'late filter')), 0)",
            "late filter",
        ),
        (
            "NTH(MAP(@a, x -> ASSERT(x < 3, 'upstream')), ASSERT(false, 'index'))",
            "upstream",
        ),
        (
            "SLICE(FILTER(@a, x -> x > 3), ASSERT(false, 'offset'), ASSERT(false, 'length'))",
            "offset",
        ),
        (
            "@a |> FILTER(x -> x > 3) |> SLICE(0, ASSERT(false, 'length'))",
            "length",
        ),
        ("FIRST(TAKE(@a, ASSERT(false, 'bound')))", "bound"),
        ("FILTER(@a, x -> x)[ASSERT(false, 'key')]", "key"),
        ("MAP(@a, x -> x)[true]", "Dynamic field access requires"),
        (
            "NTH(FILTER(@a, x -> x), null)",
            "NTH: index must be a number",
        ),
        ("NTH(@a, 0, ASSERT(false, 'extra'))", "extra"),
        ("COUNT(TAKE(@a, @missing))", "missing"),
        ("DROP(1, 0)", "DROP: first argument must be an array"),
        ("SLICE(null, 0)", "SLICE: first argument must be an array"),
    ];
    for (expr, message) in cases {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let err = exec.execute(&q).unwrap_err().to_string();
        assert!(err.contains(message), "{expr}: {err}");
    }
}
