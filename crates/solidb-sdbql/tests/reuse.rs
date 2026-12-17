use serde_json::{json, Value};
use solidb_sdbql::{
    sdbql::{parse, QueryExecutor},
    storage::StorageEngine,
};
use std::time::Instant;

const SHARED:&str="LET a=(FOR i IN items FILTER i.bucket >= 4 FILTER i.bucket == 7 COLLECT AGGREGATE n=SUM(i.amount) RETURN n)
LET b=(FOR i IN items FILTER i.bucket >= 4 FILTER i.bucket == 8 COLLECT AGGREGATE n=COUNT() RETURN n) RETURN [a,b]";
const SLICE: &str =
    "RETURN SLICE((FOR i IN @rows SORT i.bucket DESC,i.amount RETURN i._key), 120,20)";
const CHOICE: &str =
    "FOR i IN items COLLECT AGGREGATE n=SUM(@use == 'amount' ? i.amount : i.bucket) RETURN n";
const DOCS: &str = "RETURN DOCUMENT('items',@ids)";
fn setup(n: usize) -> (tempfile::TempDir, StorageEngine, Value) {
    let dir = tempfile::tempdir().unwrap();
    let e = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    e.create_database("shop".into()).unwrap();
    let c = e
        .get_database("shop")
        .unwrap()
        .get_or_create_collection("items")
        .unwrap();
    let rows: Vec<_> = (0..n)
        .map(|i| json!({"_key":format!("k{i}"),"bucket":i%13,"amount":i%97}))
        .collect();
    for chunk in rows.chunks(2000) {
        c.insert_batch(chunk.to_vec()).unwrap();
    }
    (dir, e, Value::Array(rows))
}
fn executor(e: &StorageEngine, rows: Value) -> QueryExecutor<'_> {
    QueryExecutor::with_database_and_bind_vars(
        e,
        "shop".into(),
        [
            ("rows".into(), rows),
            (
                "ids".into(),
                Value::Array((0..4000).map(|i| json!(format!("k{i}"))).collect()),
            ),
            ("use".into(), json!("amount")),
        ]
        .into(),
    )
    .with_scan_threads(3, 10)
}
#[test]
#[ignore = "direct executor without result cache"]
fn timings() {
    let (_d, e, rows) = setup(42260);
    let exec = executor(&e, rows);
    for (label, text) in [
        ("slice", SLICE),
        ("shared", SHARED),
        ("choice", CHOICE),
        ("docs", DOCS),
    ] {
        let q = parse(text).unwrap();
        let expected = exec.execute(&q).unwrap();
        let mut samples = Vec::new();
        for _ in 0..21 {
            let start = Instant::now();
            let output = exec.execute(&q).unwrap();
            samples.push(start.elapsed());
            assert_eq!(output, expected);
        }
        samples.sort();
        println!("{label} {:?} {:?}", samples[10], samples[19]);
    }
}

#[test]
fn shared_filters_keep_each_aggregate_independent() {
    use solidb_sdbql::storage::keyspace::DocumentReads;
    use std::sync::Arc;
    let (_d, e, rows) = setup(1000);
    for text in [
        SHARED.to_string(),
        SHARED
            .replace("i.bucket == 7", "i.bucket < 1")
            .replace("SUM(i.amount)", "AVG(i.amount)")
            .replace("COUNT()", "COUNT(i.missing)"),
        SHARED.replace("i.bucket >= 4", "i.bucket < 0"),
    ] {
        let q = parse(&text).unwrap();
        let reads = Arc::new(DocumentReads::default());
        let fast = executor(&e, rows.clone())
            .with_document_reads(Some(reads.clone()))
            .execute(&q)
            .unwrap();
        let ordinary = executor(&e, rows.clone())
            .with_streaming_collect(false)
            .execute(&q)
            .unwrap();
        assert_eq!(fast, ordinary);
        assert_eq!(reads.total(), Some(1000));
    }
}

#[test]
fn stable_array_slices() {
    let (_d, e, rows) = setup(320);
    let fast = executor(&e, rows.clone());
    let slow = executor(&e, rows).with_array_subqueries(false);
    for expr in [
        "SLICE(X, 0, 3)",
        "SLICE(X,-9,4)",
        "SLICE(X,5,-12)",
        "SLICE(X, 12, 0)",
        "TAKE(X,4)",
        "DROP(X,313)",
        "SKIP(X,999)",
        "X",
    ] {
        let sql = format!(
            "RETURN {}",
            expr.replace(
                'X',
                "(FOR i IN @rows SORT i.missing, i.bucket DESC RETURN i._key)"
            )
        );
        let q = parse(&sql).unwrap();
        assert_eq!(
            fast.execute(&q).unwrap(),
            slow.execute(&q).unwrap(),
            "{sql}"
        );
    }
    let q=parse("LET rows=@rows LET keys=(FOR i IN rows SORT i.bucket DESC RETURN i._key) RETURN [LENGTH(keys),SLICE(keys,5,10)]").unwrap();
    assert_eq!(fast.execute(&q).unwrap(), slow.execute(&q).unwrap());
}

#[test]
fn bind_choice_does_not_change_the_prepared_tree() {
    let (_d, e, rows) = setup(150);
    let q = parse(CHOICE).unwrap();
    for field in ["amount", "bucket", "amount"] {
        let exec = QueryExecutor::with_database_and_bind_vars(
            &e,
            "shop".into(),
            [("use".into(), json!(field))].into(),
        );
        let expected = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[field].as_u64().unwrap())
            .sum::<u64>();
        assert_eq!(exec.execute(&q).unwrap(), [json!(expected)]);
    }
}
