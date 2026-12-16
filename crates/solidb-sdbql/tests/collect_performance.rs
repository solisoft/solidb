use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};

fn storage() -> (tempfile::TempDir, StorageEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("xl".into()).unwrap();
    engine
        .get_database("xl")
        .unwrap()
        .get_or_create_collection("actions")
        .unwrap();
    (dir, engine)
}

#[test]
fn keyed_sums_use_collect_equality_and_sum_precision() {
    let (_dir, engine) = storage();
    let input = json!([
        [1, null], [null, 4], ["1", 1], [1.0, 3], [1, 2], [true, 5],
        ["skip", false], ["skip", "6"], ["skip", []], ["skip", {}],
        [{"k":[1]}, 6], [{"k":[1.0]}, -2], [[0], 0], ["f", 1e30],
        ["f", 0.125], ["f", -1e30], ["n", 9007199254740993_i64], ["n", 2],
        [9007199254740992_i64, 1], [9007199254740993_i64, 2], [9007199254740992.0, 3]
    ]);
    let ex = QueryExecutor::with_bind_vars(&engine, [("rows".into(), input)].into());
    let q = parse("FOR r IN @rows COLLECT AGGREGATE s=sum_by_key(r[0],r[1]) RETURN s").unwrap();
    let result = ex.execute(&q).unwrap();
    assert_eq!(
        result,
        [json!([
            {"key":null,"amount":4}, {"key":"1","amount":1}, {"key":1.0,"amount":5},
            {"key":true,"amount":5}, {"key":{"k":[1]},"amount":4}, {"key":[0],"amount":0},
            {"key":"f","amount":0.125}, {"key":"n","amount":9007199254740995_i64},
            {"key":9007199254740992_i64,"amount":4},{"key":9007199254740993_i64,"amount":2}
        ])]
    );
    assert!(result[0][2]["key"].is_f64());
    for rows in ["[]", "[{}]", "[{k:1,v:null}]"] {
        let q = parse(&format!(
            "FOR r IN {rows} COLLECT AGGREGATE x=SUM_BY_KEY(r.k,r.v) RETURN x"
        ))
        .unwrap();
        assert_eq!(ex.execute(&q).unwrap(), [json!([])]);
    }
    for args in ["", "r", "r,r,r"] {
        assert!(parse(&format!(
            "FOR r IN [1] COLLECT AGGREGATE x=SUM_BY_KEY({args}) RETURN x"
        ))
        .is_err());
    }
}

#[test]
fn per_group_and_subtotal_distributions() {
    let (_dir, engine) = storage();
    for modifier in ["ROLLUP", "CUBE"] {
        let q = parse(&format!(
            "FOR r IN [[1,'x',3],[2,'x',4],[2,'y',5]]
            COLLECT k=r[0] {modifier} AGGREGATE s=SUM_BY_KEY(r[1],r[2]) RETURN [k,s]"
        ))
        .unwrap();
        assert_eq!(
            QueryExecutor::new(&engine).execute(&q).unwrap(),
            [
                json!([1,[{"key":"x","amount":3}]]),
                json!([2,[{"key":"x","amount":4},{"key":"y","amount":5}]]),
                json!([null,[{"key":"x","amount":7},{"key":"y","amount":5}]])
            ]
        );
    }
}

fn executor(engine: &StorageEngine) -> QueryExecutor<'_> {
    QueryExecutor::with_database_and_bind_vars(
        engine,
        "xl".into(),
        [
            ("offset".into(), json!(3)),
            ("limit".into(), json!(7)),
            ("one".into(), json!(1)),
        ]
        .into(),
    )
}

#[test]
fn keyed_distributions_on_stored_fields_match_materialized_input() {
    let (_dir, engine) = storage();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    for i in 0..900 {
        c.insert(
            json!({"_key":format!("s{i:04}"), "scope":format!("p{}",i%37),
            "owner": i%5, "a":{"hours":i%8}}),
        )
        .unwrap();
    }
    let q = parse(
        "FOR d IN actions FILTER d.owner != 4
        COLLECT AGGREGATE n=COUNT(),s=SUM_BY_KEY(d.scope,d.a.hours),
        o=SUM_BY_KEY(d.owner,d.a.hours>0?d.a.hours:null),c=SUM_BY_KEY(d.scope,@one)
        RETURN [n,s,o,c]",
    )
    .unwrap();
    let check = || {
        let expected = executor(&engine)
            .with_streaming_collect(false)
            .execute(&q)
            .unwrap();
        for typed in [true, false] {
            for threads in [1, 3] {
                assert_eq!(
                    executor(&engine)
                        .with_typed_collect(typed)
                        .with_scan_threads(threads, 1)
                        .execute(&q)
                        .unwrap(),
                    expected
                );
            }
        }
        expected
    };
    let rows = check();
    assert_eq!(rows[0][0], 720);
    assert_eq!(rows[0][1].as_array().unwrap().len(), 37);
    assert_eq!(rows[0][2].as_array().unwrap().len(), 4);
    // Fewer than one periodic budget check. The final check must still
    // account for keys held across several distributions.
    assert!(executor(&engine)
        .with_max_intermediate_rows(50)
        .execute(&q)
        .is_err());
    for (i, key) in [
        json!(9007199254740992_i64),
        json!(9007199254740993_i64),
        json!(9007199254740992.0),
        json!({"k":2}),
        json!([1]),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        c.insert(json!({"_key":format!("s{i}500a"),"scope":key,"owner":0,"a":{"hours":1}}))
            .unwrap();
    }
    c.insert(json!({"owner":1, "a":{"hours":2}})).unwrap();
    c.insert(json!({"owner":1, "scope":"missing_hours"}))
        .unwrap();
    check();
}

#[test]
fn group_rank_matches_full_sort_including_boundary_ties() {
    let (_dir, engine) = storage();
    let db = engine.get_database("xl").unwrap();
    let c = db.get_or_create_collection("actions").unwrap();
    for i in 0..1024 {
        c.insert(
            json!({"_key":format!("k{i:04}"),"scope":format!("p{:03}",(i*53)%256),
            "h":(i%8) as f64 - 2.5,"owner":i%113, "bad":if i==0 {"invalid"} else {"1"}}),
        )
        .unwrap();
    }
    for group in [
        "scope=d.scope AGGREGATE h=SUM(d.h), n=COUNT()",
        "scope=d.scope WITH COUNT INTO h",
        "scope=d.owner AGGREGATE h=COUNT(d.h)",
        "scope=d.scope ROLLUP AGGREGATE h=SUM(d.h)",
        "scope=d.scope AGGREGATE h=SUM(d.h) FILTER h < 12",
    ] {
        for sort in [
            "h DESC,scope ASC",
            "h ASC,scope DESC",
            "h DESC",
            "h,ABS(h) DESC,scope",
        ] {
            let base = format!("FOR d IN actions COLLECT {group} SORT {sort}");
            let full = parse(&format!("{base} RETURN [scope,h]")).unwrap();
            let expected = executor(&engine)
                .with_streaming_collect(false)
                .execute(&full)
                .unwrap();
            for limit in ["@offset,@limit", "0", "1", "1000"] {
                let q = parse(&format!("{base} LIMIT {limit} RETURN [scope,h]")).unwrap();
                let (skip, take) = match limit {
                    "@offset,@limit" => (3, 7),
                    _ => (0, limit.parse().unwrap()),
                };
                let actual = executor(&engine)
                    .with_scan_threads(3, 10)
                    .execute(&q)
                    .unwrap();
                assert_eq!(
                    actual,
                    expected
                        .iter()
                        .skip(skip)
                        .take(take)
                        .cloned()
                        .collect::<Vec<_>>(),
                    "{base} LIMIT {limit}"
                );
            }
        }
    }
    let failed = parse(
        "FOR d IN actions COLLECT k=d.scope AGGREGATE n=COUNT(), b=DEC_SUM(d.bad)
                        SORT n DESC,k DESC LIMIT 1 RETURN [k,b]",
    )
    .unwrap();
    assert!(executor(&engine).execute(&failed).is_err());
    let ranked = parse(
        "FOR d IN actions COLLECT k=d.scope AGGREGATE n=COUNT()
                        SORT n DESC,k DESC LIMIT 1 RETURN k",
    )
    .unwrap();
    assert!(executor(&engine)
        .with_max_intermediate_rows(50)
        .execute(&ranked)
        .is_err());
}
