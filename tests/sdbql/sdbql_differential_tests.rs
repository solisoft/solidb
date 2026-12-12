//! Generated queries, each answered by every execution path, compared with
//! the plainest one (card #1175).
//!
//! A query can be answered by the generic row loop, the typed and raw-row
//! scans, the parallel scans, the streaming COLLECT, an index lookup or an
//! index-ordered scan. Each is a shortcut that must give what the plain
//! evaluation gives; hand-written cases (`same_everywhere`) cover the
//! shapes someone thought of. Here a generator writes FOR / FILTER / LET /
//! COLLECT / SORT / LIMIT / RETURN queries over documents of mixed types,
//! and each is run:
//!
//! - as the oracle: over the materialised rows (a binding read from storage), with streaming, typed reads and threads off;
//! - over the collection without indexes and over a copy with indexes, each
//!   in four modes: generic, typed, parallel (4 threads) and the defaults.
//!
//! Results must be equal: as lists when the SORT is total (it ends on
//! `d._key`, or on every group key), as multisets otherwise. Both sides
//! failing is agreement; one failing is not. A second check (TLP, from
//! SQLancer) splits the rows by a generated predicate: `FILTER p`,
//! `FILTER NOT (p)` and the rows where `p` fails (`TRY`) must count the
//! whole collection between them, on every path.
//!
//! The data holds what the index codec got wrong before version 2 (card
//! #1190): -0.0, integers beyond 2^53, arrays, objects, NUL in a string.
//!
//! `SOLIDB_DIFF_SEED=<n>` repeats one seed, `SOLIDB_DIFF_SEEDS` runs seeds
//! 1 to n (4 by default), `SOLIDB_DIFF_QUERIES` sets the number of queries
//! per seed (150). A failure prints the seed, the query and
//! each side's answer.

use serde_json::{json, Value};
use solidb::sdbql::{parse, BindVars, QueryExecutor};
use solidb::storage::{IndexType, StorageEngine};
use tempfile::TempDir;

const DB: &str = "diff";
const DOCS: usize = 300;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

// ------------------------------------------------------------------ data

const WORDS: &[&str] = &["", "a", "ab", "abc", "b", "B", "zz", "é", "a b", "10", "2"];

/// A scalar of any type an indexed field may hold.
fn value(rng: &mut Rng) -> Value {
    match rng.below(14) {
        0 => Value::Null,
        1 => json!(rng.chance(50)),
        2..=4 => json!(rng.below(11) as i64 - 5),
        5 => json!((rng.below(9) as f64 - 4.0) / 4.0 + 0.5),
        6 => json!(*rng.pick(&[1.0, -0.0, 0.0])),
        // Around 2^53, where an f64 stops holding every integer.
        7 => json!((1i64 << 53) + rng.below(5) as i64 - 2),
        8 => rng
            .pick(&[json!([9]), json!([10]), json!([1, 2]), json!([])])
            .clone(),
        9 => rng
            .pick(&[
                json!({"a": 1}),
                json!({"a": 1.0, "b": null}),
                json!({"b": 0}),
            ])
            .clone(),
        10 => json!(*rng.pick(&["a\u{0}b", "a\u{1}", "a\u{0}"])),
        _ => json!(*rng.pick(WORDS)),
    }
}

fn document(rng: &mut Rng, i: usize) -> Value {
    let mut d = serde_json::Map::new();
    d.insert("_key".into(), json!(format!("k{i:03}")));
    if rng.chance(90) {
        d.insert("x".into(), value(rng));
    }
    if rng.chance(85) {
        d.insert("y".into(), json!(rng.below(10)));
    }
    if rng.chance(80) {
        d.insert("s".into(), json!(*rng.pick(WORDS)));
    }
    match rng.below(5) {
        0 => {}
        1 => {
            d.insert("n".into(), json!(*rng.pick(&["12", "x"])));
        }
        2 => {
            d.insert("n".into(), json!(rng.below(1000) as i64 - 500));
        }
        _ => {
            d.insert("n".into(), json!((rng.below(2001) as f64 - 1000.0) / 8.0));
        }
    }
    match rng.below(4) {
        0 => {}
        1 => {
            d.insert("a".into(), json!("flat"));
        }
        _ => {
            d.insert("a".into(), json!({"b": value(rng)}));
        }
    }
    if rng.chance(70) {
        let t: Vec<Value> = (0..rng.below(4)).map(|_| value(rng)).collect();
        d.insert("t".into(), Value::Array(t));
    }
    d.insert("g".into(), json!(*rng.pick(&["red", "green", "blue"])));
    Value::Object(d)
}

fn engine(seed: u64) -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let docs: Vec<Value> = (0..DOCS).map(|i| document(&mut rng, i)).collect();
    for name in ["c", "ci"] {
        db.create_collection(name.to_string(), None).unwrap();
        db.get_collection(name)
            .unwrap()
            .insert_batch(docs.clone())
            .unwrap();
    }
    let ci = db.get_collection("ci").unwrap();
    for (name, fields, kind) in [
        ("p_x", vec!["x"], IndexType::Persistent),
        ("p_y", vec!["y"], IndexType::Persistent),
        ("h_s", vec!["s"], IndexType::Hash),
        ("p_ab", vec!["a.b"], IndexType::Persistent),
        ("p_n", vec!["n"], IndexType::Persistent),
        ("p_gy", vec!["g", "y"], IndexType::Persistent),
    ] {
        ci.create_index(
            name.to_string(),
            fields.into_iter().map(String::from).collect(),
            kind,
            false,
        )
        .unwrap();
    }
    (engine, tmp)
}

// ------------------------------------------------------------- generator

/// A literal as SDBQL text.
fn literal(rng: &mut Rng) -> String {
    match rng.below(12) {
        0 => "null".into(),
        1 => "[1, 'a', null]".into(),
        _ => value(rng).to_string(),
    }
}

/// A field read, or the LET variable when there is one.
fn field(rng: &mut Rng, has_let: bool) -> String {
    let fields = [
        "d.x",
        "d.y",
        "d.s",
        "d.n",
        "d.a.b",
        "d.a",
        "d.t[0]",
        "d.g",
        "d.missing",
    ];
    if has_let && rng.chance(15) {
        "v".into()
    } else {
        rng.pick(&fields).to_string()
    }
}

/// A scalar expression: a field, or a function or an operator over one.
fn scalar(rng: &mut Rng, has_let: bool) -> String {
    let f = field(rng, has_let);
    match rng.below(14) {
        0 => format!("{f} + {}", rng.below(5)),
        1 => format!("{f} * 2"),
        2 => format!("LENGTH({f})"),
        3 => format!("TO_NUMBER({f})"),
        4 => format!("TO_STRING({f})"),
        5 => format!("LOWER({f})"),
        6 => format!("({f} == null ? 'none' : {f})"),
        7 => format!("ABS(TO_NUMBER({f}))"),
        8 => format!("TYPENAME({f})"),
        _ => f,
    }
}

/// A predicate, nested to `depth`.
fn predicate(rng: &mut Rng, has_let: bool, depth: usize) -> String {
    if depth > 0 && rng.chance(35) {
        let a = predicate(rng, has_let, depth - 1);
        let b = predicate(rng, has_let, depth - 1);
        return match rng.below(3) {
            0 => format!("({a} AND {b})"),
            1 => format!("({a} OR {b})"),
            _ => format!("NOT ({a})"),
        };
    }
    let f = if rng.chance(75) {
        field(rng, has_let)
    } else {
        scalar(rng, has_let)
    };
    match rng.below(12) {
        0 => format!(
            "{f} IN [{}, {}, {}]",
            literal(rng),
            literal(rng),
            literal(rng)
        ),
        1 => format!("{f} NOT IN [{}, {}]", literal(rng), literal(rng)),
        2 => format!("{f} LIKE '{}%'", rng.pick(&["a", "", "b", "1"])),
        3 => format!("{f} == null"),
        4 => format!("{f} != null"),
        5 => format!("{} {} {f}", literal(rng), rng.pick(&["<", ">=", "=="])),
        6 => f,
        _ => format!(
            "{f} {} {}",
            rng.pick(&["==", "!=", "<", "<=", ">", ">="]),
            literal(rng)
        ),
    }
}

fn aggregate(rng: &mut Rng, has_let: bool) -> String {
    let e = scalar(rng, has_let);
    match rng.below(11) {
        0 => "COUNT()".into(),
        1 => format!("COUNT({e})"),
        2 => format!("SUM({e})"),
        3 => format!("AVG({e})"),
        4 => format!("MIN({e})"),
        5 => format!("MAX({e})"),
        6 => format!("COUNT_DISTINCT({e})"),
        7 => format!("SORTED_UNIQUE({e})"),
        8 => "BIT_OR(d.y)".into(),
        9 => format!("FIRST({e})"),
        _ => format!("LAST({e})"),
    }
}

/// A generated query over `SRC`, and whether its answer is ordered.
fn query(rng: &mut Rng) -> (String, bool) {
    let mut q = String::from("FOR d IN SRC");
    for _ in 0..rng.below(3) {
        q.push_str(&format!(" FILTER {}", predicate(rng, false, 2)));
    }
    let has_let = rng.chance(30);
    if has_let {
        q.push_str(&format!(" LET v = {}", scalar(rng, false)));
        if rng.chance(50) {
            q.push_str(&format!(" FILTER {}", predicate(rng, true, 1)));
        }
    }
    let limit = |rng: &mut Rng| {
        if rng.chance(50) {
            format!(" LIMIT {}, {}", rng.below(5), 1 + rng.below(30))
        } else {
            format!(" LIMIT {}", 1 + rng.below(40))
        }
    };
    let ordered;
    match rng.below(10) {
        // COLLECT by one or two keys.
        0..=2 => {
            let two = rng.chance(30);
            q.push_str(&format!(" COLLECT k = {}", scalar(rng, has_let)));
            if two {
                q.push_str(" , g = d.g");
            }
            let aggs: Vec<String> = (0..rng.below(3))
                .map(|i| format!("a{i} = {}", aggregate(rng, has_let)))
                .collect();
            if !aggs.is_empty() {
                q.push_str(&format!(" AGGREGATE {}", aggs.join(", ")));
            } else if rng.chance(40) {
                q.push_str(" WITH COUNT INTO a0");
            }
            let keys = if two { "k, g" } else { "k" };
            ordered = rng.chance(60);
            if ordered {
                let dir = rng.pick(&["", " DESC"]);
                let sort = if two {
                    format!(" SORT k{dir}, g")
                } else {
                    format!(" SORT k{dir}")
                };
                q.push_str(&sort);
                if rng.chance(40) {
                    q.push_str(&limit(rng));
                }
            }
            let mut ret = vec![keys.to_string()];
            if q.contains("AGGREGATE") || q.contains("COUNT INTO") {
                let n = if q.contains("COUNT INTO") {
                    1
                } else {
                    aggs.len()
                };
                ret.extend((0..n).map(|i| format!("a{i}")));
            }
            q.push_str(&format!(" RETURN [{}]", ret.join(", ")));
        }
        // COLLECT AGGREGATE over everything.
        3 => {
            let aggs: Vec<String> = (0..1 + rng.below(3))
                .map(|i| format!("a{i} = {}", aggregate(rng, has_let)))
                .collect();
            let names: Vec<String> = (0..aggs.len()).map(|i| format!("a{i}")).collect();
            q.push_str(&format!(
                " COLLECT AGGREGATE {} RETURN [{}]",
                aggs.join(", "),
                names.join(", ")
            ));
            ordered = true;
        }
        // Rows, sorted or not.
        _ => {
            ordered = rng.chance(60);
            if ordered {
                let dir = rng.pick(&["", " DESC"]);
                q.push_str(&format!(" SORT {}{dir}, d._key", scalar(rng, has_let)));
                if rng.chance(60) {
                    q.push_str(&limit(rng));
                }
            }
            let ret = match rng.below(6) {
                0 => "d._key".to_string(),
                1 => format!("[d._key, {}]", scalar(rng, has_let)),
                2 => "{k: d._key, x: d.x, y: d.y, a: d.a}".to_string(),
                3 => format!("{{k: d._key, e: {}}}", scalar(rng, has_let)),
                4 if has_let => "[d._key, v]".to_string(),
                // The whole document, less what differs between the two
                // collections (_id, _rev and the timestamps).
                _ => "UNSET(d, '_id', '_rev', '_created_at', '_updated_at')".to_string(),
            };
            q.push_str(&format!(" RETURN {ret}"));
        }
    }
    (q, ordered)
}

// ----------------------------------------------------------------- paths

#[derive(Clone, Copy, Debug)]
enum Mode {
    Generic,
    Typed,
    Parallel,
    Defaults,
}

fn run(engine: &StorageEngine, q: &str, mode: Option<Mode>) -> Result<Vec<Value>, String> {
    let query = parse(q).map_err(|e| format!("parse: {e}"))?;
    // An identity subquery can be flattened into an indexed scan. Keep the
    // oracle independent of that rewrite by supplying a materialised array.
    let mut vars = BindVars::new();
    if mode.is_none() {
        let collection = engine
            .get_database(DB)
            .unwrap()
            .get_collection("c")
            .unwrap();
        let docs = collection.scan_values(None);
        assert_eq!(docs.len(), DOCS);
        vars.insert("snapshot".into(), Value::Array(docs));
    }
    let base = QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), vars);
    let exec = match mode {
        // The oracle: nothing but the row loop.
        None => base
            .with_streaming_collect(false)
            .with_typed_collect(false)
            .with_scan_threads(1, 1),
        Some(Mode::Generic) => base
            .with_streaming_collect(true)
            .with_typed_collect(false)
            .with_scan_threads(1, 1),
        Some(Mode::Typed) => base.with_typed_collect(true).with_scan_threads(1, 1),
        Some(Mode::Parallel) => base.with_typed_collect(true).with_scan_threads(4, 2),
        Some(Mode::Defaults) => base,
    };
    exec.execute(&query).map_err(|e| e.to_string())
}

/// `value` with every number that is an integer written as one: `2.0`
/// and `2` are the same value in SDBQL, and a group whose rows hold both
/// shows the first row's spelling, which the row order decides.
fn integral(value: &Value) -> Value {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => json!(f as i64),
            _ => value.clone(),
        },
        Value::Array(items) => Value::Array(items.iter().map(integral).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), integral(v))).collect())
        }
        _ => value.clone(),
    }
}

fn canonical(rows: &[Value], ordered: bool) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|row| integral(row).to_string()).collect();
    if !ordered {
        out.sort();
    }
    out
}

fn same(a: &Result<Vec<Value>, String>, b: &Result<Vec<Value>, String>, ordered: bool) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => canonical(a, ordered) == canonical(b, ordered),
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

fn differential(seed: u64, queries: usize) {
    let (engine, _tmp) = engine(seed);
    let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let mut failures = Vec::new();
    for _ in 0..queries {
        let (template, ordered) = query(&mut rng);
        let oracle = run(&engine, &template.replace("SRC", "@snapshot"), None);
        if let Err(e) = &oracle {
            assert!(
                !e.starts_with("parse"),
                "the generator wrote {template}: {e}"
            );
        }
        for src in ["c", "ci"] {
            // FIRST and LAST take the row order, which an index lookup
            // changes (it reads the rows in the index's order): compared
            // on the collection without indexes only.
            if src == "ci" && (template.contains("FIRST(") || template.contains("LAST(")) {
                continue;
            }
            let q = template.replace("SRC", src);
            for mode in [Mode::Generic, Mode::Typed, Mode::Parallel, Mode::Defaults] {
                let got = run(&engine, &q, Some(mode));
                if !same(&oracle, &got, ordered) {
                    failures.push(format!(
                        "seed {seed}, {src} {mode:?}: {q}\n  oracle: {}\n  got:    {}",
                        short(&oracle),
                        short(&got)
                    ));
                }
            }
        }
    }
    // TLP: a predicate and its negation share the rows out.
    for _ in 0..queries / 4 {
        let p = predicate(&mut rng, false, 2);
        let count = |src: &str, p: &str, mode| {
            run(
                &engine,
                &format!("FOR d IN {src} FILTER {p} COLLECT WITH COUNT INTO n RETURN n"),
                mode,
            )
        };
        for src in ["c", "ci"] {
            for mode in [Mode::Generic, Mode::Typed, Mode::Parallel, Mode::Defaults] {
                // A row on which `p` fails is dropped by both FILTERs: the
                // third part, counted with TRY's fallback.
                let yes = count(src, &p, Some(mode));
                let no = count(src, &format!("NOT ({p})"), Some(mode));
                let failed = count(
                    src,
                    &format!("TRY(({p}) ? 1 : 1, 'failed') == 'failed'"),
                    Some(mode),
                );
                if let (Ok(yes), Ok(no), Ok(failed)) = (&yes, &no, &failed) {
                    let n = |v: &[Value]| v[0].as_u64().unwrap();
                    if n(yes) + n(no) + n(failed) != DOCS as u64 {
                        failures.push(format!(
                            "seed {seed}, {src} {mode:?}, TLP: FILTER {p} gives {}, its negation {}, failing {}, of {DOCS}",
                            yes[0], no[0], failed[0]
                        ));
                    }
                } else {
                    failures.push(format!(
                        "seed {seed}, {src} {mode:?}, TLP: {p}: {yes:?} {no:?} {failed:?}"
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} divergences:\n{}",
        failures.len(),
        failures
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn short(r: &Result<Vec<Value>, String>) -> String {
    let s = match r {
        Ok(rows) => Value::Array(rows.clone()).to_string(),
        Err(e) => format!("error: {e}"),
    };
    if s.len() > 400 {
        let head: String = s.chars().take(400).collect();
        format!("{head}… ({} chars)", s.len())
    } else {
        s
    }
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[test]
fn generated_queries_agree_on_every_path() {
    let queries = env("SOLIDB_DIFF_QUERIES").unwrap_or(150) as usize;
    match env("SOLIDB_DIFF_SEED") {
        Some(seed) => differential(seed, queries),
        None => {
            for seed in 1..=env("SOLIDB_DIFF_SEEDS").unwrap_or(4) {
                differential(seed, queries);
            }
        }
    }
}
