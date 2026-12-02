//! Columnar maintenance while writes and reads go on (card #1182).
//!
//! Two writers insert batches of every size and delete some of what they
//! wrote; a maintenance thread compacts, prunes the old rows by retention,
//! adds and drops a column and builds an index, over and over; two readers
//! scan the whole collection through SDBQL the whole time. Every row says
//! what it must hold (`g` and `y` follow from `k`), so a reader sees at once
//! a row lost twice, read half-way or from two schemas mixed. At the end the
//! rows are exactly those inserted and not deleted, before and after a
//! reopen.

use serde_json::{json, Map, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::columnar::ColumnarIndexType;
use solidb::sync::columnar;
use solidb::{ColumnDef, ColumnType, CompressionType, StorageEngine};
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tempfile::TempDir;

const OLD: u64 = 3_000;

fn column(name: &str, data_type: ColumnType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        data_type,
        nullable,
        indexed: false,
        index_type: None,
    }
}

fn row(k: i64) -> Value {
    json!({"k": k, "g": format!("g{}", k.rem_euclid(5)), "y": k * 2})
}

/// A UUIDv7 id at `ms`, `n` in its last bits.
fn id_at(ms: u64, n: u64) -> String {
    let value = ((ms as u128) << 80) | (0x7u128 << 76) | (0x8u128 << 60) | n as u128;
    uuid::Uuid::from_u128(value).to_string()
}

fn run(engine: &StorageEngine, q: &str) -> Result<Vec<Value>, String> {
    QueryExecutor::with_database(engine, "app".to_string())
        .execute(&parse(q).unwrap())
        .map_err(|e| e.to_string())
}

/// Every row whole and right for its `k`, no `k` twice: the keys, or what
/// is wrong.
fn check(rows: &[Value]) -> Result<BTreeSet<i64>, String> {
    let mut seen = BTreeSet::new();
    for r in rows {
        let k = r[0]
            .as_i64()
            .ok_or_else(|| format!("a row without k: {r}"))?;
        if r[1] != json!(format!("g{}", k.rem_euclid(5))) || r[2] != json!(k * 2) {
            return Err(format!("row {k} read wrong: {r}"));
        }
        if !seen.insert(k) {
            return Err(format!("row {k} read twice"));
        }
    }
    Ok(seen)
}

#[test]
fn maintenance_under_writes_and_reads_loses_and_mixes_nothing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("data");
    let engine = StorageEngine::new(path.to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("app".to_string()).unwrap();
    let db = engine.get_database("app").unwrap();
    let col = columnar::create(
        &db,
        None,
        "metrics",
        vec![
            column("k", ColumnType::Int64, false),
            column("g", ColumnType::String, false),
            column("y", ColumnType::Int64, false),
        ],
        CompressionType::Lz4,
    )
    .unwrap();

    // Old rows, a millisecond apart from the epoch's first seconds, in
    // blocks of 300: the retention takes them all.
    for chunk in 0..OLD / 300 {
        let rows: Vec<(String, Map<String, Value>)> = (0..300)
            .map(|i| {
                let n = chunk * 300 + i;
                let k = -1 - n as i64;
                (id_at(1_000 + n, n), row(k).as_object().unwrap().clone())
            })
            .collect();
        col.insert_rows_with_ids(rows).unwrap();
    }

    let done = AtomicBool::new(false);
    let live: Mutex<HashSet<i64>> = Mutex::new(HashSet::new());
    let problems: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let (mut reads, mut maintenance) = (0usize, 0usize);

    std::thread::scope(|s| {
        let writers: Vec<_> = (0..2i64)
            .map(|w| {
                let (col, live, problems) = (&col, &live, &problems);
                s.spawn(move || {
                    let mut x = 0x9E37_79B9u64 + w as u64;
                    let mut next = w * 10_000_000;
                    for batch in 0..60 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let size = 1 + (x % 250) as i64;
                        let ks: Vec<i64> = (next..next + size).collect();
                        next += size;
                        let ids = match col.insert_rows(ks.iter().map(|k| row(*k)).collect()) {
                            Ok(ids) => ids,
                            Err(e) => {
                                problems.lock().unwrap().push(format!("insert: {e}"));
                                continue;
                            }
                        };
                        live.lock().unwrap().extend(ks.iter().copied());
                        // Every third batch loses its first third.
                        if batch % 3 == 0 {
                            let cut = ids.len() / 3;
                            match col.delete_rows(&ids[..cut]) {
                                Ok(_) => {
                                    let mut l = live.lock().unwrap();
                                    for k in &ks[..cut] {
                                        l.remove(k);
                                    }
                                }
                                Err(e) => problems.lock().unwrap().push(format!("delete: {e}")),
                            }
                        }
                    }
                })
            })
            .collect();

        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (engine, done, problems) = (&engine, &done, &problems);
                s.spawn(move || {
                    let mut n = 0usize;
                    while !done.load(Ordering::Acquire) {
                        match run(engine, "FOR d IN metrics RETURN [d.k, d.g, d.y]") {
                            Ok(rows) => {
                                if let Err(e) = check(&rows) {
                                    problems.lock().unwrap().push(e);
                                    return n;
                                }
                            }
                            Err(e) => problems.lock().unwrap().push(format!("read: {e}")),
                        }
                        n += 1;
                    }
                    n
                })
            })
            .collect();

        let maint = {
            let (col, done, problems) = (&col, &done, &problems);
            s.spawn(move || {
                let mut rounds = 0usize;
                let mut indexed = false;
                while !done.load(Ordering::Acquire) {
                    let step = |what: &str, r: Result<(), String>| {
                        if let Err(e) = r {
                            problems.lock().unwrap().push(format!("{what}: {e}"));
                        }
                    };
                    step(
                        "compact",
                        col.compact().map(drop).map_err(|e| e.to_string()),
                    );
                    // The old rows: ids before 1,000 + OLD ms.
                    step(
                        "prune",
                        col.prune_before(1_000 + OLD)
                            .map(drop)
                            .map_err(|e| e.to_string()),
                    );
                    step(
                        "add column",
                        col.add_column(column("extra", ColumnType::Float64, true))
                            .map_err(|e| e.to_string()),
                    );
                    step(
                        "drop column",
                        col.drop_column("extra").map_err(|e| e.to_string()),
                    );
                    if !indexed {
                        step(
                            "index",
                            col.create_index("g", ColumnarIndexType::Bitmap)
                                .map_err(|e| e.to_string()),
                        );
                        indexed = true;
                    }
                    rounds += 1;
                }
                rounds
            })
        };

        for w in writers {
            w.join().unwrap();
        }
        // A few more rounds once the writes are done, then stop.
        std::thread::sleep(std::time::Duration::from_millis(200));
        done.store(true, Ordering::Release);
        for r in readers {
            reads += r.join().unwrap();
        }
        maintenance = maint.join().unwrap();
    });

    println!("{reads} reads, {maintenance} maintenance rounds");
    let problems = problems.into_inner().unwrap();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(
        reads >= 4 && maintenance >= 2,
        "reads {reads}, maintenance rounds {maintenance}"
    );

    let want: BTreeSet<i64> = live.into_inner().unwrap().into_iter().collect();
    let got = check(&run(&engine, "FOR d IN metrics RETURN [d.k, d.g, d.y]").unwrap()).unwrap();
    assert_eq!(got.len(), want.len(), "rows after the run");
    assert_eq!(got, want);
    // A filter through the index built during the run.
    let reds = run(&engine, "FOR d IN metrics FILTER d.g == 'g3' RETURN d.k").unwrap();
    let want_reds = want.iter().filter(|k| k.rem_euclid(5) == 3).count();
    assert_eq!(reds.len(), want_reds);

    drop(col);
    drop(db);
    drop(engine);
    let engine = StorageEngine::new(path.to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let got = check(&run(&engine, "FOR d IN metrics RETURN [d.k, d.g, d.y]").unwrap()).unwrap();
    assert_eq!(got, want, "after a reopen");
}
