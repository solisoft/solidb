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
