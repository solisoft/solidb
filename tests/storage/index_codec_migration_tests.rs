//! An index written by key codec version 1 (3.3.0 and before) is brought to
//! version 2 when the engine starts (card #1190).
//!
//! The test writes what a 3.3.0 server left on disk: entries encoded the
//! old way (-0.0 apart from 0, integers beyond 2^53 as their f64, NUL
//! unescaped, arrays as JSON text) and index metadata without a `codec`
//! field. Opening the engine again with `initialize` must rebuild the index
//! that holds such values, leave alone (only marking it current) one that
//! holds none, and answer every query as the documents do.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::collection::IDX_PREFIX;
use solidb::storage::keyspace::KsDbExt;
use solidb::storage::{Collection, IndexType, StorageEngine};
use tempfile::TempDir;

/// The version 1 codec, as 3.3.0 had it.
fn v1_key(value: &Value) -> Vec<u8> {
    let mut key = Vec::new();
    match value {
        Value::Null => key.push(0x01),
        Value::Bool(b) => key.extend_from_slice(&[0x02, u8::from(*b)]),
        Value::Number(n) => {
            key.push(0x03);
            let mut bits = n.as_f64().unwrap_or(0.0).to_bits();
            if bits & 0x8000_0000_0000_0000 != 0 {
                bits = !bits;
            } else {
                bits ^= 0x8000_0000_0000_0000;
            }
            key.extend_from_slice(&bits.to_be_bytes());
        }
        Value::String(s) => {
            key.push(0x04);
            key.extend_from_slice(s.as_bytes());
            key.push(0x00);
        }
        Value::Array(_) | Value::Object(_) => {
            key.push(0x05);
            key.extend_from_slice(value.to_string().as_bytes());
            key.push(0x00);
        }
    }
    key
}

/// Rewrite `index` of `coll` as 3.3.0 wrote it.
fn as_version_1(coll: &Collection, index: &str, field: &str) {
    let cf = coll.ks.handle(&coll.db).unwrap();
    let prefix = format!("{IDX_PREFIX}{index}:");
    let old: Vec<Vec<u8>> = coll
        .db
        .prefix_iterator_ks(&cf, prefix.as_bytes())
        .flatten()
        .map(|(k, _)| k.to_vec())
        .take_while(|k| k.starts_with(prefix.as_bytes()))
        .collect();
    for key in old {
        coll.db.delete_ks(&cf, &key).unwrap();
    }
    for doc in coll.all() {
        let doc = doc.to_value();
        let value = doc.get(field).cloned().unwrap_or(Value::Null);
        if value.is_null() {
            continue; // sparse
        }
        let key_text = doc["_key"].as_str().unwrap();
        let entry = format!("{prefix}{}:{key_text}", hex::encode(v1_key(&value)));
        coll.db
            .put_ks(&cf, entry.as_bytes(), key_text.as_bytes())
            .unwrap();
    }
    let meta_key = Collection::idx_meta_key(index);
    let mut meta: Value =
        serde_json::from_slice(&coll.db.get_ks(&cf, &meta_key).unwrap().unwrap()).unwrap();
    meta.as_object_mut().unwrap().remove("codec");
    coll.db
        .put_ks(&cf, &meta_key, serde_json::to_vec(&meta).unwrap())
        .unwrap();
    coll.invalidate_index_meta();
}

fn run(engine: &StorageEngine, q: &str) -> Vec<Value> {
    QueryExecutor::with_database(engine, "d".to_string())
        .execute(&parse(q).unwrap())
        .unwrap()
}

fn sorted(mut rows: Vec<Value>) -> Vec<Value> {
    rows.sort_by_key(|v| v.to_string());
    rows
}

#[test]
fn a_version_1_index_is_rebuilt_at_startup() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    {
        let engine = StorageEngine::new(&path).unwrap();
        engine.initialize().unwrap();
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        let c = db.get_collection("c").unwrap();
        let values = [
            json!(0),
            json!(-0.0),
            json!(9007199254740992u64),
            json!(9007199254740993u64),
            json!([9]),
            json!([10]),
            json!("a"),
            json!("a\u{0}b"),
            json!(7),
        ];
        for (i, x) in values.iter().enumerate() {
            c.insert(json!({"_key": format!("k{i}"), "x": x, "y": i}))
                .unwrap();
        }
        c.create_index("ix".into(), vec!["x".into()], IndexType::Persistent, false)
            .unwrap();
        c.create_index("iy".into(), vec!["y".into()], IndexType::Persistent, false)
            .unwrap();
        as_version_1(&c, "ix", "x");
        as_version_1(&c, "iy", "y");
        // Read with the version 2 codec, the version 1 entries of the
        // values whose key changed are stale, and those values missing.
        assert!(!c.check_indexes().unwrap().consistent);
    }

    let engine = StorageEngine::new(&path).unwrap();
    engine.initialize().unwrap();
    let c = engine
        .get_database("d")
        .unwrap()
        .get_collection("c")
        .unwrap();
    for index in c.get_all_indexes() {
        assert_eq!(
            index.codec,
            solidb::storage::codec::CODEC_VERSION,
            "{}",
            index.name
        );
    }
    let report = c.check_indexes().unwrap();
    assert!(
        report.consistent,
        "{}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    for q in [
        "FOR d IN c FILTER d.x >= [9] RETURN d._key",
        "FOR d IN c FILTER d.x == 0 RETURN d._key",
        "FOR d IN c FILTER d.x == 9007199254740993 RETURN d._key",
        "FOR d IN c FILTER d.x > 'a' RETURN d._key",
        "FOR d IN c FILTER d.y >= 3 RETURN d._key",
    ] {
        let via_rows = q.replace("FOR d IN c", "FOR d IN @snapshot");
        let oracle = QueryExecutor::with_database_and_bind_vars(
            &engine,
            "d".to_string(),
            [("snapshot".into(), Value::Array(c.scan_values(None)))].into(),
        );
        assert_eq!(
            sorted(run(&engine, q)),
            sorted(oracle.execute(&parse(&via_rows).unwrap()).unwrap()),
            "{q}"
        );
    }
    assert_eq!(
        sorted(run(&engine, "FOR d IN c FILTER d.x >= [9] RETURN d._key")),
        vec![json!("k4"), json!("k5")]
    );
    assert_eq!(
        sorted(run(&engine, "FOR d IN c FILTER d.x == 0 RETURN d._key")),
        vec![json!("k0"), json!("k1")]
    );
    // A unique index now tells the two ids apart, and 0 from -0.0.
    c.create_index("ux".into(), vec!["y".into()], IndexType::Persistent, true)
        .unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("ids".to_string(), None).unwrap();
    let ids = db.get_collection("ids").unwrap();
    ids.create_index("u".into(), vec!["id".into()], IndexType::Persistent, true)
        .unwrap();
    ids.insert(json!({"id": 9007199254740992u64})).unwrap();
    ids.insert(json!({"id": 9007199254740993u64})).unwrap();
    ids.insert(json!({"id": 0})).unwrap();
    assert!(ids.insert(json!({"id": -0.0})).is_err());
}

/// Beyond 2^53 an index count reads the integer asked for, not its f64:
/// `== 9007199254740993` counted the two `9007199254740992` (the
/// differential test's seed 16).
#[test]
fn an_index_count_beyond_2_53_counts_the_integer_asked_for() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let coll = db.get_collection("c").unwrap();
    coll.create_index(
        "p_n".to_string(),
        vec!["n".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    let base = 9_007_199_254_740_992i64;
    coll.insert_batch(vec![
        json!({"_key": "a", "n": base}),
        json!({"_key": "b", "n": base}),
        json!({"_key": "c", "n": base + 1}),
        json!({"_key": "d", "n": base + 2}),
    ])
    .unwrap();
    for (n, keys) in [
        ("9007199254740993", vec!["c"]),
        ("9007199254740992", vec!["a", "b"]),
        ("9007199254740992.0", vec!["a", "b"]),
        ("9007199254740994", vec!["d"]),
    ] {
        assert_eq!(
            run(
                &engine,
                &format!("FOR d IN c FILTER d.n == {n} COLLECT WITH COUNT INTO k RETURN k")
            ),
            vec![json!(keys.len())],
            "count of == {n}"
        );
        assert_eq!(
            run(
                &engine,
                &format!("RETURN LENGTH(FOR d IN c FILTER d.n == {n} RETURN 1)")
            ),
            vec![json!(keys.len())],
            "LENGTH of == {n}"
        );
        assert_eq!(
            sorted(run(
                &engine,
                &format!("FOR d IN c FILTER d.n == {n} RETURN d._key")
            )),
            keys.iter().map(|k| json!(k)).collect::<Vec<_>>(),
            "rows of == {n}"
        );
    }
}
