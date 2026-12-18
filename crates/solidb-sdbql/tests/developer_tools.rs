use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};

fn setup() -> (tempfile::TempDir, StorageEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("shop".into()).unwrap();
    engine
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    (dir, engine)
}
fn run(engine: &StorageEngine, q: &str) -> Vec<Value> {
    QueryExecutor::with_database(engine, "shop".into())
        .execute(&parse(q).unwrap_or_else(|e| panic!("{q} {e}")))
        .unwrap_or_else(|e| panic!("{q} {e}"))
}

#[test]
fn transformations() {
    let (_d, e) = setup();
    for (expr, expected) in [
        ("TRY_CAST('bad','int',7)", json!(7)),
        ("TRY_CAST(' 12 ','int')", json!(12)),
        (
            "JSON_PATH({a:[{x:1},{},{x:null}]},'$.a[*].x')",
            json!([1, null]),
        ),
        (
            "JSON_PATCH({'a/b':1},JSON_DIFF({'a/b':1},{'~':2}))",
            json!({"~":2}),
        ),
        (
            "ARRAY_CHANGES_BY([{id:1},{id:2}],[{id:2,x:1},{id:3}],'id')",
            json!({"added":[{"id":3}],"removed":[{"id":1}],"updated":[{"before":{"id":2},"after":{"id":2,"x":1}}]}),
        ),
        ("ZIP_WITH([1,2],[4,5],(x,y) -> x+y)", json!([5, 7])),
        (
            "MERGE_INTERVALS([[2,4],[1,2],[6,9]])",
            json!([[1, 4], [6, 9]]),
        ),
        ("NORMALIZE_UNICODE('é')", json!("é")),
        ("CASEFOLD('Straße')", json!("strasse")),
        (
            "REGEX_CAPTURE('ab','(?P<a>a)(?P<c>c)?')",
            json!({"a":"a","c":null}),
        ),
        (
            "PARSE_CSV(TO_CSV([['a,b',2],['c',null]]))",
            json!([["a,b", "2"], ["c", ""]]),
        ),
        (
            "BUILD_URL({host:'example.org',params:{q:'a b'}})",
            json!("https://example.org/?q=a+b"),
        ),
        ("TEMPLATE('Hi {{p.name}}',{p:{name:'Jo'}})", json!("Hi Jo")),
        (
            "OBJECT_COMPACT({a:false,b:0,c:{d:null},e:[null]})",
            json!({"a":false,"b":0,"e":[null]}),
        ),
        ("ARRAY_INSERT_AT([1,2],2,3)", json!([1, 2, 3])),
        ("ARRAY_MOVE([1,2,3],0,2)", json!([2, 3, 1])),
        (
            "NATURAL_SORT(['x10','x2','x02'])",
            json!(["x2", "x02", "x10"]),
        ),
        ("TRUNCATE_WORDS('a b c',2)", json!("a b…")),
        (
            "MOVING_SUM([null,2,4,null,null],2)",
            json!([null, 2.0, 6.0, 4.0, null]),
        ),
        ("WEIGHTED_PERCENTILE([9,2,3],[1,3,0],50)", json!(2.0)),
        (
            "GAP_FILL([{t:2000,v:2},{t:0,v:1}],'1s',0)",
            json!([{"t":0,"v":1},{"t":1000,"v":0},{"t":2000,"v":2}]),
        ),
        (
            "UNPIVOT(PIVOT([{r:1,c:'x',v:2},{r:1,c:'x',v:3}],'r','c','v'))",
            json!([{"key":1,"column":"x","value":5}]),
        ),
        (
            "CROSS_TAB([{r:1,c:'x'},{r:'1',c:'x'}],'r','c')",
            json!([{"key":1,"values":{"x":1}},{"key":"1","values":{"x":1}}]),
        ),
        ("VECTOR_CENTROID([[3,4],null],true)", json!([0.6, 0.8])),
        ("LENGTH(GEO_BUFFER([0,0],100,8).coordinates[0])", json!(9)),
        (
            "GEO_ROUTE_DISTANCE([[0,0],[1,0],[0,0]]) > 222000",
            json!(true),
        ),
    ] {
        assert_eq!(run(&e, &format!("RETURN {expr}")), vec![expected], "{expr}")
    }
}

#[test]
fn invalid_inputs() {
    let (_d, e) = setup();
    for expr in [
        "ZIP_WITH([1],[],(x,y)->x)",
        "GAP_FILL([{t:0,v:0},{t:100000,v:1}],1)",
        "MOVING_SUM([],0)",
        "WEIGHTED_PERCENTILE([1],[-1],50)",
        "ARRAY_MOVE([],0,1)",
        "JSON_PATH({},'$..x')",
        "ARRAY_CHANGES_BY([],[{id:1},{id:1}],'id')",
        "BUILD_URL({host:'a@b'})",
        "GEO_BUFFER([180,0],100)",
        "TO_CSV([[1],[1,2]])",
        "VECTOR_CENTROID([[1],[1,2]])",
        "MERGE_INTERVALS([[2,1]])",
    ] {
        let query = parse(&format!("RETURN {expr}")).unwrap();
        assert!(
            QueryExecutor::with_database(&e, "shop".into())
                .execute(&query)
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn language_extensions() {
    let (_d, e) = setup();
    let plan = run(
        &e,
        "EXPLAIN ADVISOR INSERT {_key:'a'} INTO items RETURNING NEW._key",
    );
    assert_eq!(plan[0]["plan_only"], true);
    assert_eq!(run(&e, "FOR d IN items RETURN d"), Vec::<Value>::new());
    assert_eq!(
        run(&e, "INSERT {_key:'a'} INTO items RETURNING NEW._key"),
        vec![json!("a")]
    );
    let plan = run(
        &e,
        "EXPLAIN ADVISOR FOR d IN items FILTER d.x == 1 SORT d.y LIMIT 2000,5 RETURN d",
    );
    assert!(plan[0]["advice"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["kind"] == "offset"));
    assert_eq!(
        run(
            &e,
            "FOR d IN items LIMIT 1 REMOVE d IN items RETURNING OLD._key"
        ),
        vec![json!("a")]
    );
    assert_eq!(run(&e,"LET factor=3 LET scaled=x -> x*factor LET price=(x,y) -> scaled(x)+y FOR i IN [1,2] RETURN [price(i,1),price(i,2)]"),vec![json!([4,5]),json!([7,8])]);
    assert_eq!(
        run(&e, "PIVOT [{r:1,c:'x',v:3}] BY r,c SUM v"),
        vec![json!([{"key":1,"values":{"x":3}}])]
    );
    let rows=run(&e,"FOR d IN [1,2] COLLECT a=d,b=1 GROUPING SETS ((b),()) AGGREGATE n=SUM(d) RETURN [a,b,n,GROUPING(a)]");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.contains(&json!([null, 1, 3, 1])), "{rows:?}");
    assert_eq!(
        run(&e, "FOR d IN [] COLLECT a=d GROUPING SETS ((a)) RETURN a"),
        Vec::<Value>::new()
    );
    assert_eq!(
        run(
            &e,
            "FOR d IN [] COLLECT a=d GROUPING SETS (()) WITH COUNT INTO n RETURN n"
        ),
        vec![json!(0)]
    );
    for q in [
        "RETURNING 1",
        "LET f=x->x RETURN f(1,2)",
        "FOR d IN [] COLLECT a=d GROUPING SETS ((b)) RETURN a",
        "FOR d IN [] COLLECT a=d GROUPING SETS ((a),(a)) RETURN a",
    ] {
        assert!(parse(q).is_err(), "{q}")
    }
}

#[test]
fn boundary_cases() {
    let (_d, e) = setup();
    for (q,v) in [
        ("RETURN WEIGHTED_PERCENTILE([1,2],[7,93],7)",json!(1.0)),
        ("RETURN WEIGHTED_PERCENTILE([1,2],[0,0],100)",Value::Null),
        ("RETURN VECTOR_CENTROID([[1,2],[-1,-2]],true)",json!([0.0,0.0])),
        ("RETURN JSON_PATCH([1],JSON_DIFF([1],{x:2}))",json!({"x":2})),
        ("RETURN JSON_PATCH({'':1},JSON_DIFF({'':1},{'':2}))",json!({"":2})),
        ("RETURN MERGE_INTERVALS([['2026-01-01','2026-01-02'],['2026-01-02','2026-01-04']],false)",json!([["2026-01-01","2026-01-02"],["2026-01-02","2026-01-04"]])),
        ("RETURN GAP_FILL([{t:1,v:1},{t:3,v:3}],1)",json!([{"t":1,"v":1},{"t":2,"v":null},{"t":3,"v":3}])),
        ("LET double=x -> x*2 RETURN MAP([1,2], x -> double(x))",json!([2,4])),
        ("RETURN ZIP_WITH([],[],(x,y)->x+y)",json!([])),
    ]{assert_eq!(run(&e,q),vec![v],"{q}")}
    let many = (0..65).map(|_| "f(0)").collect::<Vec<_>>().join(",");
    assert!(parse(&format!("LET f=x->x RETURN [{many}]")).is_err());
    let plan = run(
        &e,
        "EXPLAIN ADVISOR FOR d IN items FILTER d.x==5 SORT d.x RETURN d",
    );
    for kind in ["full_scan", "sort"] {
        assert!(
            plan[0]["advice"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["kind"] == kind),
            "{plan:?}"
        )
    }
}
