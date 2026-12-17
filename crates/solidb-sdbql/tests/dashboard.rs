use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, query_cache::cache_key_for, QueryExecutor, QueryPrincipal},
    storage::{keyspace::DocumentReads, StorageEngine},
};
use std::sync::Arc;

fn setup() -> (tempfile::TempDir, StorageEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.create_database("shop".into()).unwrap();
    let db = engine.get_database("shop").unwrap();
    let items = db.get_or_create_collection("items").unwrap();
    let rows = (0..1024).map(|i| {
        let tag = if i % 2 == 0 { "a" } else { "b" };
        json!({"_key":format!("d{i}"),"sku":i,"amount":1,"meta":{"v":i},"tag":tag})
    });
    items.insert_batch(rows.collect()).unwrap();
    (dir, engine)
}

fn measured(engine: &StorageEngine, text: &str, expected: Option<u64>) -> Vec<Value> {
    let reads = Arc::new(DocumentReads::default());
    let rows = QueryExecutor::with_database(engine, "shop".into())
        .with_scan_threads(3, 10)
        .with_document_reads(Some(reads.clone()))
        .execute(&parse(text).unwrap())
        .unwrap();
    assert_eq!(reads.total(), expected, "{text}");
    rows
}

#[test]
fn distributions() {
    let (_d, e) = setup();
    assert_eq!(
        measured(
            &e,
            "FOR i IN items COLLECT AGGREGATE f=FACET(i.tag), s=SUM(i.amount) RETURN [f,s]",
            Some(1024)
        ),
        [json!([{"a":512,"b":512},1024])]
    );
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let run = |s: &str| exec.execute(&parse(s).unwrap());
    assert_eq!(
        run("FOR v IN [['a','a',null],null,1,'1',true,[]] COLLECT AGGREGATE f=FACET(v) RETURN f")
            .unwrap(),
        [json!({"a":1,"1":2,"true":1})]
    );
    let calendar="FOR v IN [['2024-02-28','2024-03-01',6],[null,'2024-02-29',1],['2024-03-03',null,-1],[null,null,99]] COLLECT AGGREGATE f=SPREAD_SUM(v[0],v[1],v[2],
        'month') RETURN f";
    assert_eq!(
        run(calendar).unwrap(),
        [json!({"2024-02-01":5.0,"2024-03-01":1.0})]
    );
    for expr in [
        "FACET([[1]])",
        "SPREAD_SUM('2025-02-29',null,1,'month')",
        "SPREAD_SUM('2024-02-02','2024-01-01',1,'week')",
        "SPREAD_SUM(null,null,1,'bad')",
    ] {
        assert!(run(&format!("FOR v IN [1] COLLECT AGGREGATE f={expr} RETURN f")).is_err());
    }
}

#[test]
fn pages() {
    let (_d, e) = setup();
    assert_eq!(
        measured(
            &e,
            "FOR i IN items FILTER i.sku >= 4 SORT i.sku DESC PAGINATE 2, 3 RETURN i.sku",
            Some(1024)
        ),
        [json!({"items":[1020,1019,1018],"total":1020,"page":2,"pages":340,"has_more":true})]
    );
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("p".into(), json!(99))].into(),
    )
    .with_max_intermediate_rows(30);
    for (query, total) in [
        ("FOR i IN [1,2] PAGINATE @p, 2 RETURN i", 2),
        ("FOR i IN items SORT i.sku PAGINATE 1, 5 RETURN i.sku", 1024),
        ("FOR i IN items COLLECT t=i.tag PAGINATE 1,1 RETURN t", 2),
        ("FOR i IN [] PAGINATE 1,1 RETURN i", 0),
    ] {
        let v = exec.execute(&parse(query).unwrap()).unwrap();
        assert_eq!(v[0]["total"], total, "{query} {v:?}");
    }
    for q in [
        "FOR i IN items PAGINATE 1,2 REMOVE i IN items",
        "FOR i IN items PAGINATE 1,2 RETURN DISTINCT i",
        "FOR i IN items PAGINATE 0,1 RETURN i",
        "FOR i IN items PAGINATE 1,0 RETURN i",
    ] {
        assert!(parse(q).and_then(|q| exec.execute(&q)).is_err(), "{q}");
    }
}

#[test]
fn fields_and_revisions() {
    let (_d, e) = setup();
    let binds = [("c".into(), json!("items"))].into();
    let reader = QueryPrincipal::from_roles("a", vec!["viewer".into()]);
    let sql = "RETURN COLLECTION_REVISIONS([@c,@c])";
    let q = parse(sql).unwrap();
    assert!(cache_key_for(&e, "shop", sql, &q, &binds, &reader).is_none());
    let exec =
        QueryExecutor::with_database_and_bind_vars(&e, "shop".into(), binds).with_principal(reader);
    let first = exec.execute(&q).unwrap();
    assert_eq!(first[0].as_object().unwrap().len(), 1);
    assert_eq!(
        exec.execute(&parse("RETURN DOCUMENT_FIELD(@c,['d1','x','d2','d1'],'meta.v')").unwrap())
            .unwrap(),
        [json!([1, null, 2, 1])]
    );
    assert_eq!(
        exec.execute(&parse("RETURN DOCUMENT_FIELD(@c,'d1','_key')").unwrap())
            .unwrap(),
        [json!("d1")]
    );
    let c = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    c.insert(json!({"sku":-1})).unwrap();
    assert_ne!(first, exec.execute(&q).unwrap());
}

#[test]
fn shared_scan() {
    let (_d, e) = setup();
    for (filter, count, reads) in [("i.sku >= 24", 1000, 1024), ("i.sku >= 25", 999, 2048)] {
        let q = format!(
            "LET a=(FOR i IN items FILTER i.sku >= 24 COLLECT AGGREGATE n=SUM(i.amount) RETURN n)
             LET b=(FOR i IN items FILTER {filter} COLLECT AGGREGATE n=COUNT() RETURN n)
             RETURN [a,b]"
        );
        assert_eq!(measured(&e, &q, Some(reads)), [json!([[1000], [count]])]);
    }
}

#[test]
fn permissions() {
    let (_d, e) = setup();
    let c = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    c.set_row_policy(Some("doc.sku == 2")).unwrap();
    let exec = QueryExecutor::with_database(&e, "shop".into())
        .with_principal(QueryPrincipal::from_roles("a", vec!["viewer".into()]));
    assert!(exec
        .execute(&parse("RETURN COLLECTION_REVISIONS(['items'])").unwrap())
        .is_err());
    assert_eq!(
        exec.execute(&parse("RETURN DOCUMENT_FIELD('items',['d1','d2'],'meta.v')").unwrap())
            .unwrap(),
        [json!([null, 2])]
    );
    assert_eq!(
        exec.execute(
            &parse("RETURN DOCUMENT_FIELDS('items',['d1','d2'],['meta.v','tag'])").unwrap()
        )
        .unwrap(),
        [json!([null,{"meta":{"v":2},"tag":"a"}])]
    );
    let page = exec
        .execute(&parse("FOR i IN items PAGINATE 1,3 RETURN i._key").unwrap())
        .unwrap();
    assert_eq!(page[0]["items"], json!(["d2"]));
    assert_eq!(page[0]["total"], 1);
    let p = exec
        .execute(&parse("FOR i IN items PAGINATE 1,3 FACETS {tags:i.tag} RETURN i._key").unwrap())
        .unwrap();
    assert_eq!(p[0]["facets"], json!({"tags":{"a":1}}));
}

#[test]
#[ignore = "Timing, direct execution without result cache"]
fn timings() {
    let (_d, e) = setup();
    let c = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    for batch in 0..400 {
        let rows = (0..1000).map(
            |i| json!({"_key":format!("r{batch}-{i}"),"sku":i,"amount":1,"tag":"a","meta":{"v":i}}),
        );
        c.insert_batch(rows.collect()).unwrap();
    }
    let exec = QueryExecutor::with_database(&e, "shop".into()).with_scan_threads(3, 10);
    let mut expected = None;
    let shared =
        "LET a=(FOR i IN items FILTER i.sku >= 24 COLLECT AGGREGATE n=SUM(i.amount) RETURN n)
                  LET b=(FOR i IN items FILTER i.sku >= 24 COLLECT AGGREGATE n=COUNT() RETURN n)
                  RETURN [a,b]";
    let independent = shared.replace(
        "LET b=(FOR i IN items FILTER i.sku",
        "LET b=(FOR j IN items FILTER j.sku",
    );
    let page = "FOR i IN items SORT i.sku DESC, i._key ASC PAGINATE 1,20 RETURN i._key";
    let facet = "FOR i IN items COLLECT AGGREGATE f=FACET(i.tag) RETURN f";
    for (label, sql) in [
        ("independent", independent.as_str()),
        ("shared", shared),
        ("facet", facet),
        ("page", page),
        ("page with facets", "FOR i IN items SORT i.sku DESC, i._key ASC PAGINATE 1,20 FACETS {tags:i.tag} RETURN i._key"),
        ("two groupings", "FOR i IN items COLLECT AGGREGATE a=AGGREGATE_BY(i.tag,{n:COUNT(),s:SUM(i.amount)}),b=AGGREGATE_BY(i.sku,{n:COUNT(),s:SUM(i.amount)}) RETURN [a,b]"),
    ] {
        let q = parse(sql).unwrap();
        let result = exec.execute(&q).unwrap();
        if label == "independent" {
            expected = Some(result.clone())
        }
        if label == "shared" {
            assert_eq!(Some(&result), expected.as_ref())
        }
        let mut runs = Vec::new();
        for _ in 0..11 {
            let t = std::time::Instant::now();
            let r = exec.execute(&q).unwrap();
            runs.push(t.elapsed());
            assert_eq!(r, result);
        }
        runs.sort();
        println!("{label} {:?} {:?}", runs[5], runs[10]);
    }
}

#[test]
fn indexed_and_deep_pages() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database(&e, "shop".into()).with_max_intermediate_rows(10);
    let page = exec
        .execute(&parse("FOR i IN items PAGINATE 200,5 RETURN i._key").unwrap())
        .unwrap();
    let ordinary = QueryExecutor::with_database(&e, "shop".into())
        .execute(&parse("FOR i IN items LIMIT 995,5 RETURN i._key").unwrap());
    assert_eq!(page[0]["items"].as_array().unwrap().len(), 5);
    assert_eq!(page[0]["items"], Value::Array(ordinary.unwrap()));
    let c = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    c.create_index(
        "sku".into(),
        vec!["sku".into()],
        solidb_sdbql::storage::IndexType::Persistent,
        false,
    )
    .unwrap();
    let faceted = measured(
        &e,
        "FOR i IN items SORT i.sku PAGINATE 205,5 FACETS {tags:i.tag} RETURN i.sku",
        Some(1024),
    );
    assert_eq!(faceted[0]["facets"], json!({"tags":{"a":512,"b":512}}));
    let rows = measured(
        &e,
        "FOR i IN items SORT i.sku PAGINATE 205,5 RETURN i.sku",
        Some(4),
    );
    assert_eq!(
        rows,
        [
            json!({"page":205,"pages":205,"total":1024,"items":[1020,1021,1022,1023],"has_more":false})
        ]
    );
}

#[test]
fn staged_fields() {
    use solidb_sdbql::{
        sdbql::executor::TxWriter,
        transaction::{manager::TransactionManager, IsolationLevel},
    };
    let (d, e) = setup();
    let manager = TransactionManager::new(d.path().join("txn.wal")).unwrap();
    let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
    let exec = QueryExecutor::with_database(&e, "shop".into())
        .with_transaction(TxWriter::new(manager.get(id).unwrap(), &manager));
    exec.execute(&parse("INSERT {_key:'staged',meta:{v:42}} INTO items").unwrap())
        .unwrap();
    assert_eq!(
        exec.execute(&parse("RETURN DOCUMENT_FIELDS('items','staged',['meta.v'])").unwrap())
            .unwrap(),
        [json!({"meta":{"v":42}})]
    );
    let read = parse("RETURN DOCUMENT_FIELD('items',['staged','d2'],'meta.v')").unwrap();
    assert_eq!(exec.execute(&read).unwrap(), [json!([42, 2])]);
    assert!(exec
        .execute(&parse("RETURN COLLECTION_REVISIONS(['items'])").unwrap())
        .is_err());
    manager.rollback(id).unwrap();
    assert_eq!(
        QueryExecutor::with_database(&e, "shop".into())
            .execute(&read)
            .unwrap(),
        [json!([null, 2])]
    );
}

#[test]
fn period_boundaries_and_budget() {
    let (_d, e) = setup();
    for (unit, key) in [
        ("week", "2024-12-30"),
        ("month", "2024-12-01"),
        ("quarter", "2024-10-01"),
        ("semester", "2024-07-01"),
        ("year", "2024-01-01"),
    ] {
        let exec = QueryExecutor::with_database_and_bind_vars(
            &e,
            "shop".into(),
            [("period".into(), json!(unit))].into(),
        );
        let sql="FOR i IN items COLLECT AGGREGATE t=SPREAD_SUM('2024-12-31','2025-01-01',i.amount,@period), f=FACET(i.tag) RETURN [t,f]";
        let out = exec.execute(&parse(sql).unwrap()).unwrap();
        assert_eq!(out[0][1], json!({"a":512,"b":512}));
        let sum = &out[0][0];
        if unit == "week" {
            assert_eq!(sum[key], 1024.0)
        } else {
            assert_eq!(sum[key], 512.0);
            assert_eq!(sum["2025-01-01"], 512.0)
        }
    }
    let exec = QueryExecutor::with_database(&e, "shop".into()).with_max_intermediate_rows(5);
    for agg in [
        "FACET(i.sku)",
        "SPREAD_SUM('2024-01-01','2025-01-01',1,'month')",
    ] {
        let q = parse(&format!(
            "FOR i IN items COLLECT AGGREGATE a={agg} RETURN a"
        ))
        .unwrap();
        assert!(exec.execute(&q).is_err());
    }
}

#[test]
fn page_ties_and_empty_results() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let query = |text: &str| exec.execute(&parse(text).unwrap()).unwrap();
    let ordinary = query("FOR i IN items SORT i.tag LIMIT 21,7 RETURN i._key");
    let page = query("FOR i IN items SORT i.tag PAGINATE 4,7 RETURN i._key");
    assert_eq!(page[0]["items"], Value::Array(ordinary));
    let empty = query("FOR i IN items FILTER i.sku < 0 PAGINATE 7,1 RETURN i");
    assert_eq!(
        empty,
        [json!({"page":7,"pages":0,"total":0,"items":[],"has_more":false})]
    );
}

#[test]
fn composite_ordered_pages() {
    let (_d, e) = setup();
    let items = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    for field in ["sku", "amount"] {
        items
            .create_index(
                format!("by_tag_{field}"),
                vec!["tag".into(), field.into()],
                solidb_sdbql::storage::IndexType::Persistent,
                false,
            )
            .unwrap();
    }
    for (page, values) in [
        (1, vec![0, 2, 4, 6, 8]),
        (101, vec![1000, 1002, 1004, 1006, 1008]),
        (103, vec![1020, 1022]),
        (104, vec![]),
    ] {
        let q =
            format!("FOR i IN items FILTER i.tag == 'a' SORT i.sku PAGINATE {page},5 RETURN i.sku");
        assert_eq!(
            measured(&e, &q, Some(values.len() as u64)),
            [json!({"page":page,"pages":103,"total":512,"items":values,"has_more":page<103})]
        );
    }
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("tag".into(), json!("b"))].into(),
    );
    let run = |q: &str| exec.execute(&parse(q).unwrap()).unwrap();
    for (filter, sort, total) in [
        ("i.tag == @tag", "i.amount", 512),
        ("@tag == i.tag", "i.sku", 512),
        ("i.tag == @tag", "i.sku DESC", 512),
        ("i.tag == @tag AND i.sku < 40", "i.sku", 20),
        ("i.tag == 'missing'", "i.sku", 0),
    ] {
        let start = format!("FOR i IN items FILTER {filter} SORT {sort}");
        let page = run(&format!("{start} PAGINATE 2,5 RETURN i._key"));
        assert_eq!(page[0]["total"], total);
        assert_eq!(
            page[0]["items"],
            Value::Array(run(&format!("{start} LIMIT 5,5 RETURN i._key")))
        );
    }

    let reads = Arc::new(DocumentReads::default());
    let bound = exec.with_document_reads(Some(reads.clone()));
    let q =
        parse("FOR i IN items FILTER i.tag == @tag SORT i.sku PAGINATE 1,3 RETURN i._key").unwrap();
    let result = bound.execute(&q).unwrap();
    assert_eq!(result[0]["items"], json!(["d1", "d3", "d5"]));
    assert_eq!(reads.total(), Some(3));

    items.set_row_policy(Some("doc.sku == 3")).unwrap();
    let viewer = QueryExecutor::with_database(&e, "shop".into())
        .with_principal(QueryPrincipal::from_roles("a", vec!["viewer".into()]));
    let q =
        parse("FOR i IN items FILTER i.tag == 'b' SORT i.sku PAGINATE 1,3 RETURN i._key").unwrap();
    let restricted = viewer.execute(&q).unwrap();
    assert_eq!(restricted[0]["items"], json!(["d3"]));
    assert_eq!(restricted[0]["total"], 1);
}

#[test]
fn multi_projection() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("keys".into(), json!(vec!["d1"; 513]))].into(),
    );
    let run = |q| exec.execute(&parse(q).unwrap());
    assert_eq!(
        run("RETURN DOCUMENT_FIELDS('items',['d1','absent','d1'],['sku','meta.v','missing'])")
            .unwrap(),
        [json!([{"sku":1,"meta":{"v":1}},null,{"sku":1,"meta":{"v":1}}])]
    );
    assert_eq!(
        run("RETURN DOCUMENT_FIELDS('items',@keys,['meta','meta.v'])").unwrap()[0],
        json!(vec![json!({"meta":{"v":1}}); 513])
    );
    assert!(run("RETURN DOCUMENT_FIELDS('items','d1',['meta..v'])").is_err());
}

#[test]
fn aggregate_by() {
    let (_d, e) = setup();
    let out=measured(&e,"FOR i IN items COLLECT AGGREGATE a=AGGREGATE_BY(i.tag,{n:COUNT(),s:SUM(i.amount),done:COUNT_IF(i.sku < 2)}), b=AGGREGATE_BY(i.amount,{lo:MIN(i.sku),hi:MAX(i.sku),avg:AVG(i.sku)}) RETURN [a,b]",Some(1024));
    assert_eq!(out[0][0].as_array().unwrap().len(), 2);
    for v in out[0][0].as_array().unwrap() {
        assert_eq!(v["n"], 512);
        assert_eq!(v["s"], 512);
        assert_eq!(v["done"], 1);
    }
    assert_eq!(out[0][1], json!([{"key":1,"lo":0,"hi":1023,"avg":511.5}]));
    let run = |s| {
        QueryExecutor::with_database(&e, "shop".into())
            .with_max_intermediate_rows(20)
            .execute(&parse(s).unwrap())
    };
    assert_eq!(
        run("FOR v IN [1,'1',1.0,null] COLLECT AGGREGATE g=AGGREGATE_BY(v,{n:COUNT(v)}) RETURN g")
            .unwrap(),
        [json!([{"key":1,"n":2},{"key":"1","n":1},{"key":null,"n":0}])]
    );
    assert!(
        run("FOR v IN items COLLECT AGGREGATE g=AGGREGATE_BY(v.sku,{n:COUNT()}) RETURN g").is_err()
    );
    for spec in [
        "{}",
        "{key:COUNT()}",
        "{s:SUM()}",
        "{a:COUNT(),a:SUM(v)}",
        "{x:PUSH(v)}",
    ] {
        assert!(parse(&format!(
            "FOR v IN [1] COLLECT AGGREGATE g=AGGREGATE_BY(v,{spec}) RETURN g"
        ))
        .is_err());
    }
}

#[test]
fn page_facets() {
    let (_d, e) = setup();
    let out=measured(&e,"FOR i IN items FILTER i.sku >= 4 SORT i.sku DESC PAGINATE 1,2 FACETS {tags:i.tag,amounts:i.amount} FILTER i.tag == 'a' RETURN i.sku",Some(1024));
    assert_eq!(
        out,
        [
            json!({"page":1,"pages":255,"total":510,"items":[1022,1020],"has_more":true,"facets":{"tags":{"a":510,"b":510},"amounts":{"1":1020}}})
        ]
    );
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("t".into(), json!("b"))].into(),
    );
    let run = |s| exec.execute(&parse(s).unwrap());
    let v = run("FOR i IN items PAGINATE 5,1 FACETS {tags:i.tag} FILTER i.tag == @t RETURN i.tag")
        .unwrap();
    assert_eq!(v[0]["total"], 512);
    assert_eq!(v[0]["facets"]["tags"]["a"], 512);
    let v = run("FOR i IN [['x','x'],['y'],null] PAGINATE 9,1 FACETS {tags:i} RETURN i").unwrap();
    assert_eq!(v[0]["items"], json!([]));
    assert_eq!(v[0]["facets"], json!({"tags":{"x":1,"y":1}}));
    let v = run("FOR i IN [] PAGINATE 1,1 FACETS {tags:i} RETURN i").unwrap();
    assert_eq!(v[0]["facets"], json!({"tags":{}}));
    assert!(parse("FOR v IN [1] PAGINATE 1,1 FACETS {a:v,a:v} RETURN v").is_err());
}

#[test]
fn operator_profiles() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let run = |s: &str| exec.execute(&parse(s).unwrap()).unwrap().remove(0);
    let q = "FOR i IN items FILTER i.sku >= 4 COLLECT AGGREGATE n=SUM(i.amount) RETURN n";
    assert!(run(&format!("EXPLAIN {q}")).get("steps").is_none());
    let p = run(&format!("EXPLAIN ANALYZE {q}"));
    assert_eq!(p["steps"][0]["operator"], "FOR + COLLECT");
    assert_eq!(p["steps"][0]["output_rows"], 1);
    assert!(p["steps"][0]["estimated_binding_bytes"].as_u64().unwrap() > 0);
    assert_eq!(p["documents_scanned"], 1024);
    let p=run("EXPLAIN ANALYZE LET a=(FOR i IN items COLLECT AGGREGATE n=SUM(i.amount) RETURN n) LET b=(FOR i IN items COLLECT AGGREGATE n=COUNT() RETURN n) RETURN [a,b]");
    assert_eq!(p["steps"][0]["operator"], "SHARED COLLECT");
    assert_eq!(p["documents_scanned"], 1024);
}

#[test]
fn aggregate_by_partition_order() {
    let (_d, e) = setup();
    let coll = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    let keys = [
        json!(1.0),
        json!(1),
        json!(null),
        json!("a"),
        json!(9007199254740992u64),
        json!(9007199254740993u64),
        json!(9007199254740992.0),
    ];
    coll.insert_batch(
        (0..700)
            .map(|i| json!({"_key":format!("x{i}"),"tag":keys[i%7],"amount":i}))
            .collect(),
    )
    .unwrap();
    let q=parse("FOR i IN items COLLECT AGGREGATE a=AGGREGATE_BY(i.tag,{n:COUNT(),s:SUM(i.amount),avg:AVG(i.amount),yes:COUNT_IF(i.amount>2)}),b=AGGREGATE_BY(i.amount,{n:COUNT()}) RETURN [a,b]").unwrap();
    let run = |on| {
        QueryExecutor::with_database(&e, "shop".into())
            .with_typed_collect(on)
            .with_scan_threads(3, 10)
            .execute(&q)
            .unwrap()
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn aggregate_each() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let run = |q: &str| exec.execute(&parse(q).unwrap());
    let q="FOR o IN [{v:2,a:[{k:'x',n:1},{k:'x',n:2}]},{v:5,a:[{k:'y',n:3}]},{a:null},{a:[]}] COLLECT AGGREGATE g=AGGREGATE_EACH(o.a,t -> t.k,u -> {n:COUNT(), cost:SUM(u.n*o.v)}),p=COUNT() RETURN [g,p]";
    let r = run(q).unwrap();
    assert_eq!(r[0][0][0]["n"], 2);
    assert_eq!(r[0][0][0]["cost"].as_f64(), Some(6.));
    assert_eq!(r[0][0][1]["cost"].as_f64(), Some(15.));
    assert_eq!(r[0][1], 4);
    assert_eq!(run("FOR a IN [[],null,[1,1]] COLLECT AGGREGATE g=AGGREGATE_EACH(COALESCE_EMPTY(a,[0]),t -> t,t -> {n:COUNT()}) RETURN g").unwrap(),[json!([{"key":0,"n":2},{"key":1,"n":2}])]);
    assert!(run(
        "FOR a IN [1] COLLECT AGGREGATE g=AGGREGATE_EACH(a,t -> t,t -> {n:COUNT()}) RETURN g"
    )
    .is_err());
    assert_eq!(measured(&e,"FOR i IN items COLLECT AGGREGATE g=AGGREGATE_EACH([i.amount,i.amount],t -> t,t -> {n:COUNT()}) RETURN g",Some(1024)),[json!([{"key":1,"n":2048}])]);
}

#[test]
fn spread_window() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("from".into(), json!("2024-02-29"))].into(),
    );
    let run = |q: &str| exec.execute(&parse(q).unwrap());
    let q="FOR i IN items COLLECT AGGREGATE s=SPREAD_SUM('2024-03-02','2024-02-28',{qty:i.amount,cost:-4,empty:null},'month',@from,'2024-03-01','swap') RETURN s";
    assert_eq!(
        run(q).unwrap(),
        [
            json!({"2024-02-01":{"qty":256.0,"cost":-1024.0},"2024-03-01":{"qty":256.0,"cost":-1024.0}})
        ]
    );
    assert_eq!(run("FOR i IN [1] COLLECT AGGREGATE s=SPREAD_SUM('2024-01-01',null,{qty:4},'week',null,null) RETURN s").unwrap(),[json!({"2024-01-01":{"qty":4.0}})]);
    assert_eq!(run("FOR i IN [1] COLLECT AGGREGATE s=SPREAD_SUM('2024-01-01',null,4,'week',@from,null) RETURN s").unwrap(),[json!({})]);
    assert!(run("FOR i IN [1] COLLECT AGGREGATE s=SPREAD_SUM(null,null,4,'week',@from,'2024-01-01') RETURN s").is_err());
}

#[test]
fn direct_facet_page() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database(&e, "shop".into());
    for order in [
        "",
        "SORT i.tag",
        "SORT i.missing,i.tag DESC,i.sku",
        "SORT i.sku DESC",
    ] {
        let run = |filter| {
            exec.execute(&parse(&format!("FOR i IN items {filter} {order} PAGINATE 4,7 FACETS {{labels:i.tag,missing:i.absent}} RETURN i._key")).unwrap()).unwrap()
        };
        assert_eq!(run(""), run("FILTER i.sku >= 0"));
    }
    let q = parse("FOR i IN items PAGINATE 1,1 FACETS {v:i.sku} RETURN i.tag").unwrap();
    assert!(exec.with_max_intermediate_rows(5).execute(&q).is_err());
}

#[test]
fn conditional_facet() {
    let (_d, e) = setup();
    let q="FOR i IN items COLLECT AGGREGATE a=FACET_IF(i.tag,i.sku<3),b=FACET_IF(i.tag,i.sku>=3) RETURN [a,b]";
    assert_eq!(
        measured(&e, q, Some(1024)),
        [json!([{"a":2,"b":1},{"a":510,"b":511}])]
    );
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let run = |s: &str| exec.execute(&parse(s).unwrap());
    assert_eq!(run("FOR v IN [['x','x',null],null,[]] COLLECT AGGREGATE f=FACET_IF(v,true),g=FACET_IF([[1]],false) RETURN [f,g]").unwrap(),[json!([{"x":1},{}])]);
    assert!(run("FOR v IN [1] COLLECT AGGREGATE f=FACET_IF([[v]],true) RETURN f").is_err());
    assert!(parse("FOR v IN [1] COLLECT AGGREGATE f=FACET_IF(v) RETURN f").is_err());
}

#[test]
fn top_sum() {
    let (_d, e) = setup();
    let exec = QueryExecutor::with_database_and_bind_vars(
        &e,
        "shop".into(),
        [("k".into(), json!(2))].into(),
    );
    let run = |q: &str| exec.execute(&parse(q).unwrap());
    assert_eq!(run("FOR v IN [['x',8],['z',3],['a',3],['x',-9],['q',null],['b',5]] COLLECT AGGREGATE t=TOP_SUM_BY(v[0],v[1],@k) RETURN t").unwrap(),[json!([{"key":"b","amount":5},{"key":"z","amount":3}])]);
    let v=measured(&e,"FOR i IN items COLLECT AGGREGATE t=TOP_SUM_BY(i.tag,i.amount,1),u=SUM_BY_KEY(i.tag,i.amount) RETURN [t,u]",Some(1024));
    assert_eq!(v[0][0][0], v[0][1][0]);
    assert_eq!(v[0][0].as_array().unwrap().len(), 1);
    assert_eq!(v[0][1].as_array().unwrap().len(), 2);
    assert!(run("FOR i IN [] COLLECT AGGREGATE t=TOP_SUM_BY(i,1,0) RETURN t").is_err());
    assert_eq!(
        run("FOR i IN [] COLLECT AGGREGATE t=TOP_SUM_BY(i,1,10) RETURN t").unwrap(),
        [json!([])]
    );
}

#[test]
fn sort_nulls() {
    let (_d, e) = setup();
    let q =
        parse("FOR i IN [{v:2},{},{v:1},{v:null}] SORT i.v @dir NULLS LAST RETURN i.v").unwrap();
    for (dir, expected) in [
        ("ASC", json!([1, 2, null, null])),
        ("DESC", json!([2, 1, null, null])),
    ] {
        let exec = QueryExecutor::with_database_and_bind_vars(
            &e,
            "shop".into(),
            [("dir".into(), json!(dir))].into(),
        );
        assert_eq!(Value::Array(exec.execute(&q).unwrap()), expected);
    }
    let exec = QueryExecutor::with_database(&e, "shop".into());
    let run = |s: &str| exec.execute(&parse(s).unwrap()).unwrap();
    assert_eq!(
        run("FOR v IN [2,1,null,3] SORT v DESC NULLS FIRST LIMIT 2 RETURN v"),
        [json!(null), json!(3)]
    );
    assert_eq!(
        run("FOR v IN [null,2,1] SORT v NULLS LAST PAGINATE 1,2 RETURN v")[0]["items"],
        json!([1, 2])
    );
    assert_eq!(run("FOR v IN [{n:1,id:1},{id:2},{n:null,id:3}] SORT v.n ASC NULLS LAST,v.id DESC RETURN v.id"),[json!(1),json!(3),json!(2)]);
    assert!(parse("FOR v IN [] SORT v NULLS OTHER RETURN v").is_err());
}
