//! Every index still describes its documents after a random mix of writes
//! (card #1177).
//!
//! The writes take every path that touches index entries: the collection's
//! own calls (insert, update, delete, batches), SDBQL statements (UPDATE,
//! REPLACE, REMOVE and UPSERT over many rows, a statement that fails half
//! way and is rolled back), unique values that collide, fields that come
//! and go, TRUNCATE. Every few steps `Collection::check_indexes` compares
//! each regular index (hash, persistent, compound, unique, trigram, bloom,
//! cuckoo) with the documents, and the same equality and range filters are
//! answered once through the index and once over the materialised rows.
//! At the end the engine is closed and opened again and everything is
//! checked once more.
//!
//! The values include what the index codec got wrong before version 2
//! (card #1190): -0.0, integers beyond 2^53, arrays, NUL in a string.
//!
//! A failure names its seed: `SOLIDB_WORKLOAD_SEED=<seed>` repeats that one
//! run, `SOLIDB_WORKLOAD_SEEDS` runs seeds 1 to n (6), and
//! `SOLIDB_WORKLOAD_STEPS` lengthens each run (400).

use serde_json::{json, Value};
use solidb::sdbql::QueryExecutor;
use solidb::storage::{Collection, IndexType, StorageEngine, VectorIndexConfig};
use std::collections::HashMap;
use tempfile::TempDir;

const DB: &str = "w";
const KEYS: u64 = 48;

/// xorshift64*: no dependency, the same sequence on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// A value an index may hold: small integers, floats, short strings
/// (prefixes of each other included), booleans, null.
fn value(rng: &mut Rng) -> Value {
    match rng.below(13) {
        0 => Value::Null,
        1 => json!(rng.chance(50)),
        2..=4 => json!(rng.below(7) as i64 - 3),
        5 => json!((rng.below(9) as f64 - 4.0) / 2.0 + 0.25),
        6 => json!([-0.0, 0.0, 1.0][rng.below(3) as usize]),
        7 => json!((1i64 << 53) + rng.below(5) as i64 - 2),
        8 => [json!([9]), json!([10]), json!([1, "a"]), json!({"k": 1})][rng.below(4) as usize]
            .clone(),
        9 => json!(["a\u{0}b", "a\u{1}", "a\u{0}"][rng.below(3) as usize]),
        _ => json!(["", "a", "ab", "abc", "b", "ba", "zz é"][rng.below(7) as usize]),
    }
}

fn key(rng: &mut Rng) -> String {
    format!("k{}", rng.below(KEYS))
}

/// A document's indexed fields, each present or absent: `x`, `y`, the
/// nested `a.b`, the unique `u`, the text `s`.
fn fields(rng: &mut Rng) -> serde_json::Map<String, Value> {
    let mut doc = serde_json::Map::new();
    for f in ["x", "y"] {
        if rng.chance(85) {
            doc.insert(f.to_string(), value(rng));
        }
    }
    if rng.chance(60) {
        doc.insert("a".to_string(), json!({"b": value(rng)}));
    }
    if rng.chance(50) {
        // Few values, so unique collisions are frequent.
        doc.insert("u".to_string(), json!(rng.below(12)));
    }
    if rng.chance(60) {
        let words = ["apple", "maple", "pineapple", "grape", "ape", ""];
        doc.insert("s".to_string(), json!(words[rng.below(6) as usize]));
    }
    // Exercise arrays, repeated and missing tags without changing the
    // random sequence used to reproduce old seeds.
    let x = doc.get("x").cloned().unwrap_or(Value::Null);
    let y = doc.get("y").cloned().unwrap_or(Value::Null);
    doc.insert("tags".into(), json!([x, y, "shared", x]));
    // Vectors (card #1223): a list of 0 to 3 for the multivector index,
    // sometimes one of a wrong dimension; and the vector of the index
    // generated from `s`, which documents without it await.
    if rng.chance(60) {
        let n = rng.below(4);
        let toks: Vec<Value> = (0..n)
            .map(|i| json!([rng.below(5) as f64, i as f64]))
            .collect();
        doc.insert("toks".to_string(), json!(toks));
    } else if rng.chance(10) {
        doc.insert("toks".to_string(), json!([[1.0, 2.0, 3.0]]));
    }
    if rng.chance(40) {
        doc.insert("vec".to_string(), json!([rng.below(5) as f64, 1.0]));
    }
    doc
}

fn setup(engine: &StorageEngine) -> Collection {
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let c = db.get_collection("c").unwrap();
    let index = |name: &str, fields: &[&str], kind: IndexType, unique: bool| {
        c.create_index(
            name.to_string(),
            fields.iter().map(|f| f.to_string()).collect(),
            kind,
            unique,
        )
        .unwrap();
    };
    index("tag_idx", &["tags"], IndexType::Multikey, false);
    c.create_index_with(
        "h_y".into(),
        vec!["y".into()],
        IndexType::Hash,
        false,
        false,
    )
    .unwrap();
    index("p_x", &["x"], IndexType::Persistent, false);
    index("p_xy", &["x", "y"], IndexType::Persistent, false);
    index("p_ab", &["a.b"], IndexType::Persistent, false);
    index("u_u", &["u"], IndexType::Persistent, true);
    index("t_s", &["s"], IndexType::Trigram, false);
    index("b_x", &["x"], IndexType::Bloom, false);
    index("c_y", &["y"], IndexType::Cuckoo, false);
    c.create_vector_index(
        VectorIndexConfig::new("mv".to_string(), "toks".to_string(), 2).with_multivector(true),
    )
    .unwrap();
    let mut generated = VectorIndexConfig::new("emb".to_string(), "vec".to_string(), 2);
    generated.embedding_source = Some("s".to_string());
    c.create_vector_index(generated).unwrap();
    c
}

fn run(engine: &StorageEngine, query: &str, vars: Value) -> Result<Vec<Value>, String> {
    let vars: HashMap<String, Value> = vars
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let ast = solidb::sdbql::parse(query).map_err(|e| format!("{query}: {e}"))?;
    QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), vars)
        .execute(&ast)
        .map_err(|e| e.to_string())
}

/// One random write. Errors are expected (a key or a unique value taken,
/// a document gone): what matters is that the indexes follow what was
/// written, and only that.
fn step(engine: &StorageEngine, c: &Collection, rng: &mut Rng) {
    let k = key(rng);
    let mut doc = fields(rng);
    let _ = match rng.below(13) {
        0 | 1 => {
            doc.insert("_key".to_string(), json!(k));
            c.insert(Value::Object(doc)).map(|_| ()).map_err(|e| e.to_string())
        }
        2 | 3 => {
            // A patch: null removes nothing here, it stores null.
            c.update(&k, Value::Object(doc)).map(|_| ()).map_err(|e| e.to_string())
        }
        4 => c.delete(&k).map_err(|e| e.to_string()),
        5 => {
            let docs = (0..1 + rng.below(5))
                .map(|_| {
                    let mut d = fields(rng);
                    d.insert("_key".to_string(), json!(key(rng)));
                    Value::Object(d)
                })
                .collect();
            c.insert_batch(docs).map(|_| ()).map_err(|e| e.to_string())
        }
        6 => run(
            engine,
            "FOR d IN c FILTER d.x == @v UPDATE d WITH @patch IN c",
            json!({"v": value(rng), "patch": doc}),
        )
        .map(|_| ()),
        7 => {
            doc.insert("_key".to_string(), json!(k));
            run(engine, "REPLACE @doc IN c", json!({"doc": doc})).map(|_| ())
        }
        8 => run(
            engine,
            "FOR d IN c FILTER d.y == @v OR d.a.b == @v REMOVE d IN c",
            json!({"v": value(rng)}),
        )
        .map(|_| ()),
        9 => run(
            engine,
            "UPSERT {_key: @k} INSERT MERGE(@doc, {_key: @k}) UPDATE @doc IN c",
            json!({"k": k, "doc": doc}),
        )
        .map(|_| ()),
        10 => {
            // A statement that fails part way (a unique value taken twice,
            // or a key that exists) and must leave nothing behind.
            let u = rng.below(12);
            run(
                engine,
                "FOR i IN 1..4 INSERT {_key: CONCAT(@k, '_', i), u: @u, x: i} IN c",
                json!({"k": k, "u": u}),
            )
            .map(|_| ())
        }
        11 => run(
            engine,
            "FOR d IN c FILTER d.u != null LIMIT 3 UPDATE d WITH {u: d.u + 1, s: CONCAT(d.s, 'x')} IN c",
            json!({}),
        )
        .map(|_| ()),
        _ => {
            if rng.chance(5) {
                c.truncate().map(|_| ()).map_err(|e| e.to_string())
            } else {
                // Remove a field the indexes read.
                run(
                    engine,
                    "FOR d IN c FILTER d._key == @k UPDATE d WITH {x: null, a: null} IN c OPTIONS {keepNull: false}",
                    json!({"k": k}),
                )
                .map(|_| ())
            }
        }
    };
}

fn sorted(mut rows: Vec<Value>) -> Vec<Value> {
    rows.sort_by_key(|v| v.to_string());
    rows
}

/// The index agrees with the documents, and a filter the index serves
/// answers what the same filter over the rows answers.
fn check(engine: &StorageEngine, c: &Collection, rng: &mut Rng, when: &str) {
    let report = c.check_indexes().unwrap();
    assert!(
        report.consistent,
        "{when}: {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    // An identity subquery is eligible for filter pushdown. Bind a storage
    // snapshot so that the reference cannot read the index under test.
    let snapshot = Value::Array(c.scan_values(None));
    assert_eq!(
        snapshot.as_array().unwrap().len(),
        c.count(),
        "{when}: document count"
    );
    for (field, op) in [
        ("x", "=="),
        ("x", ">="),
        ("y", "=="),
        ("y", "<"),
        ("a.b", "=="),
        ("a.b", ">"),
        ("u", "=="),
    ] {
        let v = value(rng);
        let via_index = format!("FOR d IN c FILTER d.{field} {op} @v RETURN d._key");
        let via_rows = format!("FOR d IN @snapshot FILTER d.{field} {op} @v RETURN d._key");
        let vars = json!({"v": v, "snapshot":snapshot});
        assert_eq!(
            sorted(run(engine, &via_index, vars.clone()).unwrap()),
            sorted(run(engine, &via_rows, vars).unwrap()),
            "{when}: d.{field} {op} {v}"
        );
    }
    for template in [
        "FOR d IN SRC FILTER IS_ARRAY(d.tags) AND CONTAINS_ALL(d.tags,['shared',0]) SORT d._key RETURN d._key",
        "FOR d IN SRC FILTER IS_ARRAY(d.tags) AND CONTAINS_ANY(d.tags,[null,0,1.0,0]) SORT d._key RETURN d._key",
        "FOR d IN SRC SORT d.y LIMIT 3, 5 RETURN [d.y,FULL_COUNT()]",
        "FOR d IN SRC SORT d.y LIMIT 2, 4 RETURN d.y",
    ] {
        let expected = run(
            engine,
            &template.replace("SRC", "@snapshot"),
            json!({"snapshot":snapshot}),
        ).unwrap();
        let actual = run(engine, &template.replace("SRC", "c"), json!({})).unwrap();
        assert_eq!(actual, expected, "{when}: {template}");
    }
    let via_index = sorted(
        run(
            engine,
            "FOR d IN c FILTER d.s LIKE '%ple%' RETURN d._key",
            json!({}),
        )
        .unwrap(),
    );
    let via_rows = sorted(
        run(
            engine,
            "FOR d IN @snapshot FILTER d.s LIKE '%ple%' RETURN d._key",
            json!({"snapshot":snapshot}),
        )
        .unwrap(),
    );
    assert_eq!(
        via_index, via_rows,
        "{when}: LIKE through the trigram index"
    );
}

fn workload(seed: u64, steps: usize) {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    {
        let engine = StorageEngine::new(&path).unwrap();
        engine.initialize().unwrap();
        let c = setup(&engine);
        for i in 0..steps {
            step(&engine, &c, &mut rng);
            if i % 40 == 39 {
                check(&engine, &c, &mut rng, &format!("seed {seed}, step {i}"));
            }
        }
        check(&engine, &c, &mut rng, &format!("seed {seed}, end"));
    }
    // Closed and opened again: the entries on disk are the ones checked.
    let engine = StorageEngine::new(&path).unwrap();
    engine.initialize().unwrap();
    let c = engine
        .get_database(DB)
        .unwrap()
        .get_collection("c")
        .unwrap();
    check(&engine, &c, &mut rng, &format!("seed {seed}, reopened"));
}

fn steps() -> usize {
    std::env::var("SOLIDB_WORKLOAD_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

#[test]
fn indexes_follow_a_random_mix_of_writes() {
    match std::env::var("SOLIDB_WORKLOAD_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(seed) => workload(seed, steps()),
        None => {
            let seeds = std::env::var("SOLIDB_WORKLOAD_SEEDS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(6);
            for seed in 1..=seeds {
                workload(seed, steps());
            }
        }
    }
}
