use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{executor::values_equal, parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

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
            run();
            let mut times = Vec::new();
            for _ in 0..21 {
                let t = Instant::now();
                run();
                times.push(t.elapsed());
            }
            times.sort();
            println!("{n} {expr} {:?} {:?}", times[10], times[19]);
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
    let query = parse(
        "FOR d IN actions FILTER d.scopes ANY IN @allowed COLLECT WITH COUNT INTO n RETURN n",
    )
    .unwrap();
    for rows in [256, 10000, 408000] {
        while c.count() < rows {
            let start = c.count();
            c.insert_batch((start..rows.min(start+2000)).map(|i|json!({"scopes":["missing",if i%2==0 {"xl20-P042260"} else {"absent"}]})).collect()).unwrap();
        }
        for typed in [false, true] {
            let exec = QueryExecutor::with_database_and_bind_vars(
                &engine,
                "xl".into(),
                [("allowed".into(), Value::Array(b.clone()))].into(),
            )
            .with_typed_collect(typed);
            let run = || assert_eq!(exec.execute(&query).unwrap(), [json!(rows / 2)]);
            run();
            let mut times = Vec::new();
            for _ in 0..21 {
                let t = Instant::now();
                run();
                times.push(t.elapsed());
            }
            times.sort();
            println!("{rows} rows typed={typed} {:?} {:?}", times[10], times[19]);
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
                "d.data.s ANY IN @p.ids" | "CONTAINS_ANY(d.data.s,@p.ids)"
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
            "d.data.s ALL NOT IN @p.ids",
            "d.data.s NONE IN @p.ids",
            "d.data.s AT LEAST (0) IN @p.ids",
            "d.data.s AT LEAST (1.5) IN @p.ids",
            "CONTAINS_ANY(@p.ids,d.data.s)",
            "CONTAINS_ANY(d.data.s,@p.ids)",
            "CONTAINS_ALL(@p.ids,d.data.s)",
            "CONTAINS_ALL(d.data.s,@p.ids)",
            "d.data.s ANY IN @p.ids AND LENGTH(d.data.s) > 0",
        ] {
            let reference = run(f, false);
            if !with_missing {
                assert!(reference.is_ok(), "{f} {reference:?}");
            }
            assert_eq!(run(f, true), reference, "{f}");
        }
    }
}
