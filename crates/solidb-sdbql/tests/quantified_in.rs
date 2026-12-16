use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{executor::values_equal, parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

/// Warm once, then report the median and nearest-rank p95.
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
    for n in [8, 2000, 10000, 20000, 42260] {
        let b: Vec<_> = (1..=n).map(|i| json!(format!("xl20-P{i:06}"))).collect();
        let a = Value::Array(b.iter().rev().cloned().collect());
        let executor = QueryExecutor::with_bind_vars(
            &engine,
            [("a".into(), a), ("b".into(), Value::Array(b))].into(),
        );
        for expr in [
            "@a ALL IN @b",
            "LENGTH(MINUS(@a, @b)) == 0",
            "@a ANY IN @b",
            "@a NONE IN @b",
        ] {
            let query = parse(&format!("RETURN {expr}")).unwrap();
            let run = || {
                assert_eq!(
                    executor.execute(&query).unwrap(),
                    [json!(!expr.contains("NONE"))]
                )
            };
            measure(&format!("{n} {expr}"), run);
        }
    }
}

#[test]
fn matches_linear_membership() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    for size in [0, 3, 80] {
        let mut b = vec![json!("duplicate"); size];
        if size > 0 {
            b.extend([
                json!(null),
                json!(-0.0),
                json!(true),
                json!({"b":[1.0],"a":2}),
                json!(9007199254740992_u64),
                json!(9007199254740992.0),
            ]);
        }
        for item in [
            json!("absent"),
            json!(null),
            json!(0),
            json!(false),
            json!("0"),
            json!({"a":2.0,"b":[1]}),
            json!(9007199254740993_u64),
            json!([1]),
        ] {
            for fill in [json!("missing"), json!("duplicate")] {
                let mut a = vec![fill; size];
                for pos in [None, Some(0), Some(size)] {
                    if let Some(i) = pos {
                        a.insert(i, item.clone());
                    }
                    let exec = QueryExecutor::with_bind_vars(
                        &engine,
                        [("a".into(), json!(a)), ("b".into(), json!(b))].into(),
                    );
                    for op in ["IN", "NOT IN"] {
                        let hits = a
                            .iter()
                            .filter(|v| b.iter().any(|w| values_equal(v, w)) == (op == "IN"))
                            .count();
                        for (q, expected) in [
                            ("ALL", hits == a.len()),
                            ("ANY", hits > 0),
                            ("NONE", hits == 0),
                            ("AT LEAST (2)", hits >= 2),
                        ] {
                            let query = parse(&format!("RETURN @a {q} {op} @b")).unwrap();
                            assert_eq!(
                                exec.execute(&query).unwrap(),
                                [json!(expected)],
                                "{q} {op} {item}"
                            );
                        }
                    }
                    if let Some(i) = pos {
                        a.remove(i);
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "timing, one short array per stored document"]
fn per_document_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let b: Vec<_> = (1..=42260)
        .map(|i| json!(format!("xl20-P{i:06}")))
        .collect();
    for rows in [256, 10000, 408000] {
        while c.count() < rows {
            let start = c.count();
            c.insert_batch((start..rows.min(start+2000)).map(|i|json!({"scopes":["missing",if i%2==0 {"xl20-P042260"} else {"absent"}]})).collect()).unwrap();
        }
        for (expr, typed) in [
            ("d.scopes ANY IN @allowed", false),
            ("d.scopes ANY IN @allowed", true),
            ("@allowed ANY IN d.scopes", true),
            ("LENGTH(MINUS(d.scopes, @allowed)) == 0", true),
            ("LENGTH(INTERSECTION(d.scopes, @allowed)) > 0", true),
        ] {
            let query = parse(&format!(
                "FOR d IN actions FILTER {expr} COLLECT WITH COUNT INTO n RETURN n"
            ))
            .unwrap();
            let mut ids = b.clone();
            // The first scope must be allowed for the subset check so the
            // last scope still decides whether the document passes.
            if expr.contains("MINUS") {
                ids[0] = json!("missing");
            }
            let exec = QueryExecutor::with_database_and_bind_vars(
                &engine,
                "xl".into(),
                [("allowed".into(), Value::Array(ids))].into(),
            )
            .with_typed_collect(typed);
            let run = || assert_eq!(exec.execute(&query).unwrap(), [json!(rows / 2)]);
            measure(&format!("{rows} rows {expr} typed={typed}"), run);
        }
    }
}

#[test]
fn short_row_filters_respect_the_current_rhs() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let allowed = json!((0..80).collect::<Vec<_>>());
    let exec = QueryExecutor::with_bind_vars(&engine, [("allowed".into(), allowed.clone())].into());
    for (prelude, rhs) in [
        ("", "@allowed".to_string()),
        ("LET ids = @allowed", "ids".to_string()),
        ("", allowed.to_string()),
    ] {
        let q = parse(&format!(
            "{prelude} FOR i IN 75..85 FILTER [1000, i] ANY IN {rhs} RETURN i"
        ))
        .unwrap();
        assert_eq!(
            exec.execute(&q).unwrap(),
            (75..80).map(Value::from).collect::<Vec<_>>()
        );
    }
    let q=parse("FOR i IN 1..10 LET ids = i % 2 == 0 ? @allowed : 100..180 RETURN [[1] ANY IN ids, [1] NONE IN ids, [1] ALL NOT IN ids]").unwrap();
    let expected = (1..=10)
        .map(|i| json!([i % 2 == 0, i % 2 != 0, i % 2 != 0]))
        .collect::<Vec<_>>();
    assert_eq!(exec.execute(&q).unwrap(), expected);
    let q = parse("FOR i IN 1..10 RETURN [1] ANY IN @missing").unwrap();
    assert!(exec.execute(&q).is_err());
}

#[test]
fn indexed_membership_keeps_every_numeric_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let query = parse(
        "FOR i IN 1..8 RETURN [
        @x IN @policy.ids, @x NOT IN @policy.other, [@x] ANY IN @policy.ids,
        CONTAINS_ANY(@policy.ids, [@x]), CONTAINS_ANY([@x], @policy.ids),
        CONTAINS_ALL(@policy.ids, [@x]), LENGTH(MINUS([@x], @policy.ids)),
        INTERSECTION_COUNT([@x], @policy.ids), LENGTH(REMOVE_VALUES([@x], @policy.ids)),
        @x IN (FOR v IN @policy.ids RETURN v)]",
    )
    .unwrap();
    for size in [15, 16, 64] {
        for nested in [false, true] {
            let wrap = |v: Value| if nested { json!({"n":[v]}) } else { v };
            let x = wrap(json!(9007199254740993_u64));
            let mut ids = vec![wrap(json!(9007199254740992_u64)); size];
            let other = ids.clone();
            ids[0] = wrap(json!(9007199254740992.0));
            for _ in 0..2 {
                let exec = QueryExecutor::with_bind_vars(
                    &engine,
                    [
                        ("policy".into(), json!({"ids":ids,"other":other})),
                        ("x".into(), x.clone()),
                    ]
                    .into(),
                );
                assert_eq!(
                    exec.execute(&query).unwrap(),
                    vec![json!([true, true, true, true, true, true, 0, 1, 0, true]); 8],
                    "{size} {nested}"
                );
                ids.reverse();
            }
        }
    }
}

#[test]
fn stored_membership_matches_expression_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let mut ids = vec![json!("a"); 64];
    ids.extend([
        json!(null),
        json!(false),
        json!({"k":[2]}),
        json!(9007199254740992_u64),
        json!(9007199254740992.0),
    ]);
    let run = |filter: &str, typed| {
        let q = parse(&format!(
            "FOR d IN actions FILTER {filter} COLLECT WITH COUNT INTO n RETURN n"
        ))
        .unwrap();
        let ex = QueryExecutor::with_database_and_bind_vars(
            &engine,
            "xl".into(),
            [("p".into(), json!({"ids":ids}))].into(),
        )
        .with_typed_collect(typed);
        if typed
            && matches!(
                filter,
                "d.data.s ANY IN @p.ids"
                    | "@p.ids ANY IN d.data.s"
                    | "@p.ids NONE IN d.data.s"
                    | "@p.ids ALL NOT IN d.data.s"
                    | "@p.ids AT LEAST (0.5) IN d.data.s"
                    | "CONTAINS_ANY(d.data.s,@p.ids)"
                    | "LENGTH(MINUS(d.data.s,@p.ids)) == 0"
                    | "0 < INTERSECTION_COUNT(@p.ids,d.data.s)"
            )
        {
            let notes = ex.explain(&q).unwrap().warnings;
            assert!(
                notes.iter().any(|w| w.contains("from the stored bytes")),
                "{notes:?}"
            );
        }
        ex.execute(&q).map_err(|e| e.to_string())
    };
    c.insert_batch(
        [
            json!([]),
            json!(["x", "a"]),
            json!(["a", "a"]),
            json!([false, null]),
            json!([{"k":[2.0]}]),
            json!([9007199254740993_u64]),
            json!(vec!["x"; 20]),
        ]
        .into_iter()
        .cycle()
        .take(70)
        .map(|v| json!({"data":{"s":v}}))
        .collect(),
    )
    .unwrap();
    for with_missing in [false, true] {
        if with_missing {
            c.insert_batch(vec![
                json!({}),
                json!({"data":{"s":null}}),
                json!({"data":{"s":"text"}}),
            ])
            .unwrap();
        }
        for f in [
            "d.data.s ANY IN @p.ids",
            "@p.ids ANY IN d.data.s",
            "@p.ids NONE IN d.data.s",
            "@p.ids ALL NOT IN d.data.s",
            "@p.ids AT LEAST (0.5) IN d.data.s",
            "@p.ids AT LEAST (2) IN d.data.s",
            "@p.ids ANY NOT IN d.data.s",
            "@p.ids ALL IN d.data.s",
            "d.data.s ALL NOT IN @p.ids",
            "d.data.s NONE IN @p.ids",
            "d.data.s AT LEAST (0) IN @p.ids",
            "d.data.s AT LEAST (1.5) IN @p.ids",
            "CONTAINS_ANY(@p.ids,d.data.s)",
            "CONTAINS_ANY(d.data.s,@p.ids)",
            "CONTAINS_ALL(@p.ids,d.data.s)",
            "CONTAINS_ALL(d.data.s,@p.ids)",
            "d.data.s ANY IN @p.ids AND LENGTH(d.data.s) > 0",
            "LENGTH(MINUS(d.data.s,@p.ids)) == 0",
            "0 < INTERSECTION_COUNT(@p.ids,d.data.s)",
            "COUNT(DIFFERENCE(d.data.s,@p.ids)) != 0",
            "LENGTH(REMOVE_VALUES(d.data.s,@p.ids)) < 1",
            "0.0 >= LENGTH(INTERSECTION(d.data.s,@p.ids))",
            "LENGTH(INTERSECTION(@p.ids,d.data.s)) >= 1",
            "LENGTH(MINUS(@p.ids,d.data.s)) == 0",
            "NOT (LENGTH(MINUS(d.data.s,@p.ids)) > 0)",
        ] {
            let reference = run(f, false);
            if !with_missing {
                assert!(reference.is_ok(), "{f} {reference:?}");
            }
            assert_eq!(run(f, true), reference, "{f}");
        }
    }
}

#[test]
#[ignore = "timing, repeated set operations against one bound array"]
fn per_row_set_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let ids: Vec<_> = (1..=42260)
        .map(|i| json!(format!("xl20-P{i:06}")))
        .collect();
    let exec =
        QueryExecutor::with_bind_vars(&engine, [("policy".into(), json!({"ids":ids}))].into());
    for (name, expected) in [
        ("MINUS", json!(["absent"])),
        ("INTERSECTION", json!(["xl20-P042260"])),
        ("INTERSECTION_COUNT", json!(1)),
        ("REMOVE_VALUES", json!(["absent", "absent"])),
    ] {
        let q = parse(&format!("FOR i IN 1..64 LET a = [i > 0 ? 'absent' : 'unused','xl20-P042260','absent'] RETURN {name}(a, @policy.ids)")).unwrap();
        let expected = vec![expected; 64];
        let run = || assert_eq!(exec.execute(&q).unwrap(), expected);
        measure(&format!("64 rows {name}"), run);
    }
}

#[test]
fn set_operations_reuse_each_array_only_while_it_is_bound() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let padded = |mut items: Vec<Value>| {
        items.resize(32, json!(false));
        items
    };
    let policy = json!({
        "a": padded(vec![json!(1.0),json!(null)]),
        "b": padded(vec![json!(2),json!(3)]),
        "c": padded(vec![json!(1),json!(2)]),
        "d": padded(vec![json!(1),json!(2),json!(4)]),
    });
    let exec = QueryExecutor::with_bind_vars(&engine, [("p".into(), policy)].into());
    let q = parse(
        "LET a = [1,2.0,1,3,4,null,'1']
        FOR i IN 1..16
        LET ids = i % 2 == 0 ? @p.a : @p.b
        RETURN [
            MINUS(a, ids), REMOVE_VALUES(a, ids), INTERSECTION(a, ids),
            INTERSECTION_COUNT(a, ids), INTERSECTION_COUNT(ids, a),
            DIFFERENCE(a, ids, @p.c, @p.d), INTERSECTION(a, ids, @p.c, @p.d),
            INTERSECTION_COUNT(a, ids, @p.c, @p.d),
            MINUS(a, @p.a, @p.b, @p.d)
        ]",
    )
    .unwrap();
    let expected = (1..=16)
        .map(|i| {
            if i % 2 == 0 {
                json!([
                    [2.0, 3, 4, "1"],
                    [2.0, 3, 4, "1"],
                    [1, null],
                    2,
                    2,
                    [3, "1"],
                    [1],
                    1,
                    ["1"]
                ])
            } else {
                json!([
                    [1, 4, null, "1"],
                    [1, 1, 4, null, "1"],
                    [2.0, 3],
                    2,
                    2,
                    [null, "1"],
                    [2.0],
                    1,
                    ["1"]
                ])
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(exec.execute(&q).unwrap(), expected);
    for expr in [
        "MINUS([], @p.a, @p.b, 0)",
        "INTERSECTION([], @p.a, null)",
        "INTERSECTION_COUNT([], @p.a, @p.c, @missing)",
        "REMOVE_VALUES([], null)",
    ] {
        assert!(
            exec.execute(&parse(&format!("RETURN {expr}")).unwrap())
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn intersection_count_keeps_first_array_semantics_for_large_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let mut ints = vec![json!(9007199254740992_u64); 64];
    ints.push(json!(9007199254740993_u64));
    let floats = vec![json!(9007199254740992.0); 32];
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("ints".into(), Value::Array(ints)),
            ("floats".into(), Value::Array(floats)),
        ]
        .into(),
    );
    let q = parse(
        "RETURN [INTERSECTION_COUNT(@ints,@floats), INTERSECTION_COUNT(@floats,@ints),
        LENGTH(INTERSECTION(@ints,@floats)), LENGTH(INTERSECTION(@floats,@ints)),
        MINUS(@ints,@floats),REMOVE_VALUES(@floats,@ints)]",
    )
    .unwrap();
    assert_eq!(exec.execute(&q).unwrap(), [json!([2, 1, 2, 1, [], []])]);
}

#[test]
#[ignore = "timing, counting and testing a set without returning its values"]
fn set_length_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let ids = |prefix: &str| {
        Value::Array(
            (1..=42260)
                .map(|i| json!(format!("{prefix}-P{i:06}")))
                .collect(),
        )
    };
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("a".into(), ids("xl20")),
            ("b".into(), ids("other")),
            ("c".into(), ids("xl20")),
        ]
        .into(),
    );
    for (expr, expected) in [
        ("LENGTH(MINUS(@a, @b))", json!(42260)),
        ("LENGTH(MINUS(@a, @b)) == 0", json!(false)),
        ("LENGTH(INTERSECTION(@a, @c))", json!(42260)),
        ("LENGTH(INTERSECTION(@a, @c)) > 0", json!(true)),
        ("INTERSECTION_COUNT(@a, @c) != 0", json!(true)),
        ("COUNT(REMOVE_VALUES(@a, @b))", json!(42260)),
        ("LENGTH(UNION(@a, @b))", json!(84520)),
    ] {
        let q = parse(&format!("RETURN {expr}")).unwrap();
        let run = || assert_eq!(exec.execute(&q).unwrap(), std::slice::from_ref(&expected));
        measure(expr, run);
    }
}

#[test]
fn lengths_and_empty_tests_match_materialized_sets() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let mut ids = vec![json!("x"); 32];
    ids.extend([
        json!(null),
        json!({"k":[1.0]}),
        json!(9007199254740992_u64),
        json!(9007199254740992.0),
    ]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [
            ("ids".into(), Value::Array(ids)),
            (
                "a".into(),
                json!([9007199254740993_u64,null,{"k":[1]},"x","x",2,2.0,"2"]),
            ),
            ("empty".into(), json!([])),
        ]
        .into(),
    );
    let run = |expr: &str| {
        exec.execute(&parse(&format!("RETURN {expr}")).unwrap())
            .map_err(|e| e.to_string())
    };
    for name in [
        "MINUS",
        "DIFFERENCE",
        "INTERSECTION",
        "UNION",
        "UNION_DISTINCT",
        "REMOVE_VALUES",
    ] {
        for args in [
            "@a,@ids",
            "@ids,@a",
            "@empty,@a",
            "@empty,@empty",
            "@a,@empty",
            "@ids,@ids",
            "@a,@ids,['2'],[2]",
            "@a, REVERSE(@ids)",
            "null,@ids",
            "@a,null",
            "@a,@ids,false",
            "@empty,@ids,@missing",
            "@a",
            "",
        ] {
            let set = format!("{name}({args})");
            let result = run(&set);
            let Ok(rows) = result else {
                let err = result.unwrap_err();
                for expr in [format!("LENGTH({set})"), format!("COUNT({set}) > 0")] {
                    assert_eq!(run(&expr).unwrap_err(), err, "{expr}");
                }
                continue;
            };
            let n = rows[0].as_array().map_or(0, Vec::len);
            let mut measures = vec![format!("LENGTH({set})"), format!("COUNT({set})")];
            if matches!(name, "INTERSECTION" | "UNION") && args.contains(',') {
                measures.push(format!("{name}_COUNT({args})"));
            }
            for m in measures {
                let expr=format!("[{m},{m} == 0,0.0 != {m},0 < {m},{m} > 0,{m} >= 1,1 <= {m},{m} < 1,1 > {m},{m} <= 0,0 >= {m},{m} == 1,{m} > 1]");
                assert_eq!(
                    run(&expr).unwrap(),
                    [json!([
                        n,
                        n == 0,
                        n != 0,
                        n > 0,
                        n > 0,
                        n >= 1,
                        n >= 1,
                        n < 1,
                        n < 1,
                        n == 0,
                        n == 0,
                        n == 1,
                        n > 1
                    ])],
                    "{expr}"
                );
            }
        }
    }
    // A numeric count nested inside LENGTH is the length of its decimal representation.
    assert_eq!(
        run("LENGTH(UNION_COUNT(@ids,@a)) == 0").unwrap(),
        [json!(false)]
    );
    for expr in [
        "UNION_COUNT(@a, null) > 0",
        "UNION_COUNT(@a) > 0",
        "UNION_COUNT() == 0",
        "INTERSECTION_COUNT(@empty, @ids, null) == 0",
        "LENGTH(MINUS(@a,@empty,@missing)) != 0",
        "LENGTH(UNION(@a,@ids,@missing)) != 0",
    ] {
        assert!(run(expr).is_err(), "{expr}");
    }
}

#[test]
#[ignore = "timing, permission arrays on either side of quantified membership"]
fn permission_lookup_timings() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    let ids = (1..=42260)
        .map(|i| json!(format!("xl20-P{i:06}")))
        .collect::<Vec<_>>();
    c.insert_batch(
        (0..256)
            .map(|i| {
                json!({
                    "group":if i%2==0 {"a"} else {"b"},
                    "scopes":["missing",if i%2==0 {"xl20-P042260"} else {"absent"}]
                })
            })
            .collect(),
    )
    .unwrap();
    let exec = QueryExecutor::with_database_and_bind_vars(
        &engine,
        "xl".into(),
        [("p".into(), json!({"a":ids,"b":ids}))].into(),
    );
    for (prefix, filter) in [
        ("", "@p.a ANY IN d.scopes"),
        ("", "@p.a NONE IN d.scopes"),
        ("", "@p.a ALL NOT IN d.scopes"),
        ("LET policy = @p", "d.scopes ANY IN policy.a"),
        ("", "d.scopes ANY IN @p[d.group]"),
    ] {
        let q = parse(&format!(
            "{prefix} FOR d IN actions FILTER {filter} COLLECT WITH COUNT INTO n RETURN n"
        ))
        .unwrap();
        let run = || assert_eq!(exec.execute(&q).unwrap(), [json!(128)], "{filter}");
        measure(filter, run);
    }
}

#[test]
fn reverse_overlap_preserves_direction_and_left_multiplicity() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let mut ids = vec![json!("x"); 32];
    ids.extend([
        json!(null),
        json!({"n":1}),
        json!(9007199254740992_u64),
        json!(9007199254740992.0),
    ]);
    let rows =
        json!([[],["x"],["x","x"],["other"],[null],[{"n":1.0}],[9007199254740993_u64],null,{}]);
    let exec = QueryExecutor::with_bind_vars(
        &engine,
        [("ids".into(), json!(ids)), ("rows".into(), rows.clone())].into(),
    );
    for op in ["IN", "NOT IN"] {
        let q = parse(&format!(
            "FOR r IN @rows RETURN [
            @ids ANY {op} r, @ids NONE {op} r, @ids ALL {op} r,
            @ids AT LEAST (0) {op} r, @ids AT LEAST (0.5) {op} r,
            @ids AT LEAST (1) {op} r, @ids AT LEAST (1.5) {op} r]"
        ))
        .unwrap();
        let expected = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let Some(rhs) = row.as_array() else {
                    return json!([false, false, false, false, false, false, false]);
                };
                let hits = ids
                    .iter()
                    .filter(|v| rhs.iter().any(|w| values_equal(v, w)) == (op == "IN"))
                    .count();
                json!([
                    hits > 0,
                    hits == 0,
                    hits == ids.len(),
                    true,
                    hits > 0,
                    hits > 0,
                    hits >= 2
                ])
            })
            .collect::<Vec<_>>();
        assert_eq!(exec.execute(&q).unwrap(), expected, "{op}");
    }
}

#[test]
fn dynamic_permission_lists_do_not_alias() {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let a = (0..32).collect::<Vec<_>>();
    let b = (32..64).collect::<Vec<_>>();
    let p = json!({"a":a,"b":b,"groups":[a,b]});
    let exec = QueryExecutor::with_bind_vars(&engine, [("p".into(), p)].into());
    let q = parse(
        "LET policy = @p
        FOR i IN 0..31
        LET group = i % 2 == 0 ? 'a' : 'b'
        LET changing = i % 2 == 0 ? {ids:@p.a} : {ids:@p.b}
        RETURN [1 IN @p[group], [1] ANY IN @p.groups[i % 2], @p[group] ANY IN [1],
                [1] ANY IN policy[group], CONTAINS_ANY([1], policy[group]),
                1 IN changing.ids, [1] ANY IN changing.ids,
                1 IN @p[CONCAT('',group)], [1] ANY IN @p[CONCAT('',group)],
                LENGTH(MINUS([1], @p[group])) == 0]",
    )
    .unwrap();
    let expected = (0..32)
        .map(|i| json!(vec![i % 2 == 0; 10]))
        .collect::<Vec<_>>();
    assert_eq!(exec.execute(&q).unwrap(), expected);
    assert!(exec
        .execute(&parse("RETURN [1] ANY IN @p[@missing]").unwrap())
        .is_err());
}

#[test]
#[ignore = "timing, subset order and misses"]
fn subset_timings() {
    use rand::{seq::SliceRandom, SeedableRng};
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    let b = (1..=42260)
        .map(|i| json!(format!("xl20-P{i:06}")))
        .collect::<Vec<_>>();
    let mut shuffled = b.clone();
    shuffled.shuffle(&mut rand::rngs::StdRng::seed_from_u64(42));
    for case in ["ordered", "middle", "shuffled", "first miss", "last miss"] {
        let mut a = match case {
            "middle" => b[10000..30000].to_vec(),
            "ordered" => b.clone(),
            _ => shuffled.clone(),
        };
        match case {
            "first miss" => a[0] = json!("absent"),
            "last miss" => *a.last_mut().unwrap() = json!("absent"),
            _ => {}
        }
        let exec = QueryExecutor::with_bind_vars(
            &engine,
            [
                ("a".into(), Value::Array(a)),
                ("b".into(), Value::Array(b.clone())),
            ]
            .into(),
        );
        for expr in ["@a ALL IN @b", "LENGTH(MINUS(@a,@b)) == 0"] {
            let q = parse(&format!("RETURN {expr}")).unwrap();
            let run = || assert_eq!(exec.execute(&q).unwrap(), [json!(!case.ends_with("miss"))]);
            measure(&format!("{case} {expr}"), run);
        }
    }
}
