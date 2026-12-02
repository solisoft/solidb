//! A columnar collection answers like a document collection holding the same
//! rows (card #1182).
//!
//! The same rows, nulls and missing values included, go into a document
//! collection and a columnar one (in several inserts, so several blocks).
//! Generated queries — filters on every column type, IN lists, LIKE,
//! arithmetic, SORT with LIMIT, COLLECT with aggregates, counts — run on
//! both and must give the same rows. The columnar side has its own scan,
//! filter pushdown, fold and aggregate paths; the document side is the
//! oracle.
//!
//! `SOLIDB_COLEQ_SEED` / `SOLIDB_COLEQ_SEEDS` / `SOLIDB_COLEQ_QUERIES` widen
//! the run.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::StorageEngine;
use tempfile::TempDir;

const DB: &str = "coleq";
const ROWS: usize = 400;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

const WORDS: &[&str] = &["", "a", "ab", "abc", "b", "B", "zz", "é", "a b", "10"];

/// A row: `k` unique, `g` always there, the others nullable and sometimes
/// missing, sometimes an explicit null.
fn row(rng: &mut Rng, k: usize) -> Value {
    let mut d = serde_json::Map::new();
    d.insert("k".into(), json!(k as i64));
    d.insert("g".into(), json!(*rng.pick(&["red", "green", "blue"])));
    let maybe =
        |d: &mut serde_json::Map<String, Value>, rng: &mut Rng, name: &str, v: Value| match rng
            .below(10)
        {
            0 => {}
            1 => {
                d.insert(name.into(), Value::Null);
            }
            _ => {
                d.insert(name.into(), v);
            }
        };
    let y = json!(rng.below(21) as i64 - 10);
    maybe(&mut d, rng, "y", y);
    let n = json!((rng.below(2001) as f64 - 1000.0) / 8.0);
    maybe(&mut d, rng, "n", n);
    let s = json!(*rng.pick(WORDS));
    maybe(&mut d, rng, "s", s);
    let b = json!(rng.chance(50));
    maybe(&mut d, rng, "b", b);
    let j = rng
        .pick(&[
            json!([1, 2]),
            json!([]),
            json!({"a": 1}),
            json!({"a": "x", "b": [3]}),
        ])
        .clone();
    maybe(&mut d, rng, "j", j);
    Value::Object(d)
}

fn engine(seed: u64) -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("dc".to_string(), None).unwrap();
    let column = |name: &str, ty: &str, nullable: bool| json!({"name": name, "data_type": ty, "nullable": nullable, "indexed": false, "index_type": null});
    db.create_columnar(
        "cc".to_string(),
        vec![
            column("k", "int64", false),
            column("g", "string", false),
            column("y", "int64", true),
            column("n", "float64", true),
            column("s", "string", true),
            column("b", "bool", true),
            column("j", "json", true),
        ],
    )
    .unwrap();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let rows: Vec<Value> = (0..ROWS).map(|k| row(&mut rng, k)).collect();
    let docs = db.get_collection("dc").unwrap();
    for r in &rows {
        docs.insert(r.clone()).unwrap();
    }
    // Uneven batches: several blocks, of several sizes.
    let mut at = 0;
    let mut size = 7;
    while at < rows.len() {
        let end = (at + size).min(rows.len());
        let q = format!("FOR r IN @rows INSERT r INTO cc",);
        QueryExecutor::with_database_and_bind_vars(
            &engine,
            DB.to_string(),
            [("rows".to_string(), Value::Array(rows[at..end].to_vec()))]
                .into_iter()
                .collect(),
        )
        .execute(&parse(&q).unwrap())
        .unwrap();
        at = end;
        size = size * 3 % 97 + 5;
    }
    (engine, tmp)
}

// ----------------------------------------------------------------- queries

fn literal(rng: &mut Rng, column: &str) -> String {
    match (column, rng.below(10)) {
        (_, 0) => "null".into(),
        ("y" | "k", _) => format!("{}", rng.below(25) as i64 - 12),
        ("n", _) => format!("{}", (rng.below(41) as f64 - 20.0) * 6.25),
        ("s" | "g", _) => format!(
            "{:?}",
            rng.pick(&["", "a", "ab", "b", "red", "blue", "é", "zz"])
        ),
        ("b", _) => rng.pick(&["true", "false"]).to_string(),
        _ => "1".into(),
    }
}

fn predicate(rng: &mut Rng) -> String {
    let column = *rng.pick(&["k", "g", "y", "n", "s", "b", "y", "n"]);
    let op = *rng.pick(&["==", "!=", "<", "<=", ">", ">="]);
    match rng.below(9) {
        0 => format!(
            "d.{column} IN [{}, {}, {}]",
            literal(rng, column),
            literal(rng, column),
            literal(rng, column)
        ),
        1 => format!(
            "d.{column} NOT IN [{}, {}]",
            literal(rng, column),
            literal(rng, column)
        ),
        2 => format!("d.s LIKE {:?}", rng.pick(&["a%", "%b", "_", "%", "a_"])),
        3 => format!("d.y + d.k {op} {}", rng.below(50)),
        4 => format!("d.n * 2 {op} {}", (rng.below(41) as f64 - 20.0) * 12.5),
        5 => format!("({}) OR ({})", predicate(rng), predicate(rng)),
        6 => format!("NOT ({})", predicate(rng)),
        _ => format!("d.{column} {op} {}", literal(rng, column)),
    }
}

/// A query on `{c}`, and whether its rows come in a set order.
fn query(rng: &mut Rng) -> (String, bool) {
    let mut q = String::from("FOR d IN {c}");
    for _ in 0..rng.below(3) {
        q += &format!(" FILTER {}", predicate(rng));
    }
    match rng.below(10) {
        // COLLECT by a column, with aggregates.
        0..=2 => {
            let key = *rng.pick(&["g", "b", "y", "s"]);
            let agg = *rng.pick(&["SUM", "MIN", "MAX", "AVG", "COUNT"]);
            let of = *rng.pick(&["y", "n", "k"]);
            q += &format!(
                " COLLECT key = d.{key} AGGREGATE a = {agg}(d.{of}), c = COUNT(1) RETURN {{key, a, c}}"
            );
            (q, false)
        }
        3 => {
            q += " COLLECT WITH COUNT INTO n RETURN n";
            (q, false)
        }
        // SORT on a column, the key last so the order is total.
        4..=6 => {
            let by = *rng.pick(&["y", "n", "s", "g", "b"]);
            let dir = *rng.pick(&["ASC", "DESC"]);
            q += &format!(" SORT d.{by} {dir}, d.k ASC");
            if rng.chance(60) {
                q += &format!(" LIMIT {}, {}", rng.below(5), rng.below(30) + 1);
            }
            let ret = *rng.pick(&["d.k", "[d.k, d.y, d.n]", "{k: d.k, s: d.s, b: d.b, j: d.j}"]);
            q += &format!(" RETURN {ret}");
            (q, true)
        }
        // Whole-collection aggregates through a subquery.
        7 => {
            let f = *rng.pick(&["SUM", "MIN", "MAX", "AVERAGE", "LENGTH", "COUNT_DISTINCT"]);
            let of = *rng.pick(&["y", "n", "s", "k"]);
            (format!("RETURN {f}({q} RETURN d.{of})"), false)
        }
        _ => {
            let ret = *rng.pick(&[
                "d.k",
                "{k: d.k, y: d.y, n: d.n, s: d.s}",
                "d.j",
                "[d.g, d.b]",
            ]);
            q += &format!(" RETURN {ret}");
            (q, false)
        }
    }
}

// ------------------------------------------------------------- comparison

/// Numbers rounded to 9 significant digits (sums in another order), an
/// integral float written as an integer.
fn round(v: &Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => json!(f as i64),
            Some(f) if f != 0.0 => {
                let digits = 9 - f.abs().log10().ceil() as i32;
                let m = 10f64.powi(digits);
                json!((f * m).round() / m)
            }
            _ => v.clone(),
        },
        Value::Array(a) => Value::Array(a.iter().map(round).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), round(v))).collect()),
        _ => v.clone(),
    }
}

fn canonical(rows: &[Value], ordered: bool) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|r| round(r).to_string()).collect();
    if !ordered {
        out.sort();
    }
    out
}

fn run(engine: &StorageEngine, q: &str) -> Result<Vec<Value>, String> {
    let parsed = parse(q).map_err(|e| format!("parse: {e}"))?;
    QueryExecutor::with_database(engine, DB.to_string())
        .execute(&parsed)
        .map_err(|e| e.to_string())
}

fn short(r: &Result<Vec<Value>, String>) -> String {
    let s = match r {
        Ok(rows) => format!("{} rows {}", rows.len(), Value::Array(rows.clone())),
        Err(e) => format!("error {e}"),
    };
    s.chars().take(300).collect()
}

/// The disagreements, and how many queries answered rows on both sides.
fn equivalence(seed: u64, queries: usize) -> (Vec<String>, usize) {
    let (engine, _tmp) = engine(seed);
    // The two hold the same rows.
    let all = "FOR d IN {c} SORT d.k RETURN d";
    let strip = |rows: Vec<Value>| -> Vec<Value> {
        rows.into_iter()
            .map(|r| {
                let mut o = r.as_object().cloned().unwrap_or_default();
                o.retain(|k, v| !k.starts_with('_') && !v.is_null());
                Value::Object(o)
            })
            .collect()
    };
    let d = strip(run(&engine, &all.replace("{c}", "dc")).unwrap());
    let c = strip(run(&engine, &all.replace("{c}", "cc")).unwrap());
    assert_eq!(d.len(), ROWS);
    assert_eq!(d, c, "seed {seed}: the rows differ");

    let mut rng = Rng(seed ^ 0xA5A5_5A5A);
    let mut wrong = Vec::new();
    let mut answered = 0;
    for _ in 0..queries {
        let (q, ordered) = query(&mut rng);
        let doc = run(&engine, &q.replace("{c}", "dc"));
        let col = run(&engine, &q.replace("{c}", "cc"));
        if matches!((&doc, &col), (Ok(a), Ok(_)) if !a.is_empty()) {
            answered += 1;
        }
        let same = match (&doc, &col) {
            (Ok(a), Ok(b)) => canonical(a, ordered) == canonical(b, ordered),
            (Err(_), Err(_)) => true,
            _ => false,
        };
        if !same {
            wrong.push(format!(
                "seed {seed}: {q}\n  document: {}\n  columnar: {}",
                short(&doc),
                short(&col)
            ));
        }
    }
    (wrong, answered)
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[test]
fn columnar_answers_like_a_document_collection() {
    let first = env("SOLIDB_COLEQ_SEED").unwrap_or(1);
    let seeds = env("SOLIDB_COLEQ_SEEDS").unwrap_or(3);
    let queries = env("SOLIDB_COLEQ_QUERIES").unwrap_or(300) as usize;
    let mut wrong = Vec::new();
    for seed in first..first + seeds {
        let (w, answered) = equivalence(seed, queries);
        println!("seed {seed}: {answered} of {queries} queries answered rows on both");
        // Two errors agree too: most queries must answer, or this proves little.
        assert!(
            answered * 10 >= queries * 7,
            "seed {seed}: only {answered} answered"
        );
        wrong.extend(w);
    }
    let total = wrong.len();
    wrong.truncate(15);
    assert!(total == 0, "{total} disagreements:\n{}", wrong.join("\n"));
}
