//! Search answers checked against a brute-force answer (card #1183).
//!
//! A test that only checks a search "returns something" passes when its
//! recall drops or a traversal skips a vertex. Here:
//! - vector search: recall@10 against the exact nearest neighbours, for the
//!   plain HNSW graph and the scalar-quantized one, before and after a bulk
//!   of deletes and updates, and after the engine is reopened, each held to
//!   a floor (the graph draws its levels at random: measured 0.85-0.93 from
//!   run to run, so the floors leave room);
//! - graph traversals: on a random graph with self-loops and parallel edges,
//!   every start, direction and depth range against a breadth-first search
//!   (global uniqueness), the simple paths a depth-first enumeration finds
//!   (path uniqueness), and SHORTEST_PATH lengths against BFS distances.
//!
//! The graph oracle needs SHORTEST_PATH's own shape (one row per path, see
//! card #1201) and global uniqueness as the default (`TraversalOptions`).

use rand::{Rng, SeedableRng};
use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::{StorageEngine, VectorIndexConfig, VectorQuantization};
use std::collections::{BTreeSet, HashMap, VecDeque};
use tempfile::TempDir;

// ------------------------------------------------------------ vectors

const DIM: usize = 24;

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (na * nb)
}

/// Clustered vectors: neighbourhoods a graph has to find, as real
/// embeddings have.
fn vectors(n: usize, rng: &mut rand::rngs::StdRng) -> Vec<Vec<f32>> {
    let centres: Vec<Vec<f32>> = (0..40)
        .map(|_| (0..DIM).map(|_| rng.gen_range(-1.0f32..1.0)).collect())
        .collect();
    (0..n)
        .map(|i| {
            let c = &centres[i % centres.len()];
            c.iter()
                .map(|x| x + rng.gen_range(-0.35f32..0.35))
                .collect()
        })
        .collect()
}

/// Mean recall@10 of `search` over `queries`, against `live` vectors.
fn recall(
    coll: &solidb::storage::Collection,
    live: &HashMap<String, Vec<f32>>,
    queries: &[Vec<f32>],
) -> f64 {
    let mut total = 0.0;
    for q in queries {
        let mut exact: Vec<(&String, f32)> = live.iter().map(|(k, v)| (k, cosine(q, v))).collect();
        exact.sort_by(|a, b| b.1.total_cmp(&a.1));
        let truth: BTreeSet<&String> = exact.iter().take(10).map(|(k, _)| *k).collect();
        let found = coll.vector_search("idx", q, 10, None).unwrap();
        let hit = found.iter().filter(|r| truth.contains(&r.doc_key)).count();
        total += hit as f64 / 10.0;
    }
    total / queries.len() as f64
}

fn recall_case(quantization: VectorQuantization, floor: f64, graceful: bool) {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let all = vectors(12_000, &mut rng);
    let queries: Vec<Vec<f32>> = vectors(60, &mut rng);
    let mut live: HashMap<String, Vec<f32>> = HashMap::new();
    let mut measured = Vec::new();
    {
        let engine = StorageEngine::new(&path).unwrap();
        engine.initialize().unwrap();
        engine.create_database("vec".to_string()).unwrap();
        let db = engine.get_database("vec").unwrap();
        db.create_collection("emb".to_string(), None).unwrap();
        let coll = db.get_collection("emb").unwrap();
        let docs: Vec<Value> = all
            .iter()
            .enumerate()
            .map(|(i, v)| json!({"_key": format!("d{i}"), "embedding": v}))
            .collect();
        coll.insert_batch(docs).unwrap();
        for (i, v) in all.iter().enumerate() {
            live.insert(format!("d{i}"), v.clone());
        }
        coll.create_vector_index(
            VectorIndexConfig::new("idx".to_string(), "embedding".to_string(), DIM)
                .with_quantization(quantization),
        )
        .unwrap();
        measured.push(("built", recall(&coll, &live, &queries)));

        // A fifth deleted, a tenth moved.
        for i in (0..12_000).step_by(5) {
            coll.delete(&format!("d{i}")).unwrap();
            live.remove(&format!("d{i}"));
        }
        for i in (1..12_000).step_by(10) {
            let v: Vec<f32> = (0..DIM).map(|_| rng.gen_range(-1.0f32..1.0)).collect();
            coll.update(&format!("d{i}"), json!({"embedding": v}))
                .unwrap();
            live.insert(format!("d{i}"), v);
        }
        measured.push(("after deletes and updates", recall(&coll, &live, &queries)));
        if graceful {
            // What a server does when it stops: the vector indexes, whose
            // writes are persisted on a throttle, are written out.
            engine.flush_all_stats();
        }
    }
    let engine = StorageEngine::new(&path).unwrap();
    engine.initialize().unwrap();
    let coll = engine
        .get_database("vec")
        .unwrap()
        .get_collection("emb")
        .unwrap();
    measured.push(("reopened", recall(&coll, &live, &queries)));
    for (when, r) in &measured {
        println!("{quantization:?} recall@10 {when}: {r:.3}");
        assert!(
            *r >= floor,
            "{quantization:?} recall@10 {when} is {r:.3}, under {floor}"
        );
    }
}

#[test]
fn hnsw_recall_stays_above_its_floor() {
    recall_case(VectorQuantization::None, 0.80, true);
}

#[test]
fn scalar_quantized_recall_stays_above_its_floor() {
    recall_case(VectorQuantization::Scalar, 0.78, true);
}

/// Stopped without a clean shutdown (a crash, a kill -9), the vector index
/// on disk lacks its last window of writes; the next start rebuilds it from
/// the documents. Through card #1200 it was read back as it was, and recall
/// fell to about 0.45.
#[test]
fn hnsw_recall_survives_a_crash() {
    recall_case(VectorQuantization::None, 0.80, false);
}

// ------------------------------------------------------------ graphs

const V: usize = 40;

fn graph_engine(seed: u64) -> (StorageEngine, TempDir, Vec<(usize, usize)>) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("g".to_string()).unwrap();
    let db = engine.get_database("g").unwrap();
    db.create_collection("v".to_string(), None).unwrap();
    db.create_collection("e".to_string(), Some("edge".to_string()))
        .unwrap();
    db.get_collection("v")
        .unwrap()
        .insert_batch((0..V).map(|i| json!({"_key": format!("{i}")})).collect())
        .unwrap();
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let mut edges = Vec::new();
    for _ in 0..90 {
        let a = rng.gen_range(0..V);
        // Self-loops and parallel edges included.
        let b = if rng.gen_bool(0.05) {
            a
        } else {
            rng.gen_range(0..V)
        };
        edges.push((a, b));
        if rng.gen_bool(0.05) {
            edges.push((a, b));
        }
    }
    db.get_collection("e")
        .unwrap()
        .insert_batch(
            edges
                .iter()
                .map(|(a, b)| json!({"_from": format!("v/{a}"), "_to": format!("v/{b}")}))
                .collect(),
        )
        .unwrap();
    (engine, tmp, edges)
}

fn neighbours(edges: &[(usize, usize)], dir: &str, at: usize) -> Vec<usize> {
    let mut out = Vec::new();
    for &(a, b) in edges {
        if (dir == "OUTBOUND" || dir == "ANY") && a == at {
            out.push(b);
        }
        if (dir == "INBOUND" || dir == "ANY") && b == at {
            out.push(a);
        }
    }
    out
}

fn bfs(edges: &[(usize, usize)], dir: &str, start: usize) -> HashMap<usize, usize> {
    let mut dist = HashMap::from([(start, 0)]);
    let mut queue = VecDeque::from([start]);
    while let Some(at) = queue.pop_front() {
        for n in neighbours(edges, dir, at) {
            if !dist.contains_key(&n) {
                dist.insert(n, dist[&at] + 1);
                queue.push_back(n);
            }
        }
    }
    dist
}

/// Vertices ending a path of `min..=max` edges with no vertex repeated.
fn simple_paths(
    edges: &[(usize, usize)],
    dir: &str,
    start: usize,
    min: usize,
    max: usize,
) -> BTreeSet<usize> {
    fn walk(
        edges: &[(usize, usize)],
        dir: &str,
        path: &mut Vec<usize>,
        min: usize,
        max: usize,
        out: &mut BTreeSet<usize>,
    ) {
        let depth = path.len() - 1;
        if depth >= min && depth >= 1 {
            out.insert(*path.last().unwrap());
        }
        if depth == max {
            return;
        }
        for n in neighbours(edges, dir, *path.last().unwrap()) {
            if !path.contains(&n) {
                path.push(n);
                walk(edges, dir, path, min, max, out);
                path.pop();
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(edges, dir, &mut vec![start], min, max, &mut out);
    out
}

fn keys(engine: &StorageEngine, q: &str) -> BTreeSet<usize> {
    QueryExecutor::with_database(engine, "g".to_string())
        .execute(&parse(q).unwrap())
        .unwrap()
        .into_iter()
        .map(|v| v.as_str().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn traversals_agree_with_a_brute_force_search() {
    for seed in 1..=3 {
        let (engine, _tmp, edges) = graph_engine(seed);
        let mut wrong = Vec::new();
        for start in (0..V).step_by(3) {
            for dir in ["OUTBOUND", "INBOUND", "ANY"] {
                let dist = bfs(&edges, dir, start);
                for (min, max) in [(1, 1), (1, 3), (2, 4), (0, 2)] {
                    // Global uniqueness, breadth first: each vertex once, at
                    // its shortest distance.
                    let want: BTreeSet<usize> = dist
                        .iter()
                        .filter(|(_, d)| **d >= min && **d <= max)
                        .map(|(v, _)| *v)
                        .collect();
                    let q =
                        format!("FOR x IN {min}..{max} {dir} 'v/{start}' e RETURN DISTINCT x._key");
                    let got = keys(&engine, &q);
                    if got != want {
                        wrong.push(format!("seed {seed}: {q}: got {got:?}, want {want:?}"));
                    }
                    if min >= 1 && max <= 3 {
                        let want = simple_paths(&edges, dir, start, min, max);
                        let q = format!(
                            "FOR x IN {min}..{max} {dir} 'v/{start}' e OPTIONS {{uniqueVertices: 'path', order: 'dfs'}} RETURN DISTINCT x._key"
                        );
                        let got = keys(&engine, &q);
                        if got != want {
                            wrong.push(format!("seed {seed}: {q}: got {got:?}, want {want:?}"));
                        }
                    }
                }
                // SHORTEST_PATH: as many vertices as the BFS distance + 1.
                for end in [(start + 7) % V, (start + 19) % V] {
                    // One row per path (the end vertex, the path in `p`;
                    // not a row per vertex as in AQL: card #1201), whose
                    // vertices are as many as the BFS distance + 1.
                    let q = format!(
                        "FOR x, ed, p IN SHORTEST_PATH 'v/{start}' TO 'v/{end}' {dir} e RETURN LENGTH(p.vertices)"
                    );
                    let got: Vec<u64> = QueryExecutor::with_database(&engine, "g".to_string())
                        .execute(&parse(&q).unwrap())
                        .unwrap()
                        .iter()
                        .map(|v| v.as_u64().unwrap())
                        .collect();
                    let want: Vec<u64> =
                        dist.get(&end).map(|d| *d as u64 + 1).into_iter().collect();
                    if got != want {
                        wrong.push(format!("seed {seed}: {q}: {got:?}, BFS says {want:?}"));
                    }
                    // AQL's order, the direction first (card #1201): the same.
                    let aql = format!(
                        "FOR x, ed, p IN {dir} SHORTEST_PATH 'v/{start}' TO 'v/{end}' e RETURN LENGTH(p.vertices)"
                    );
                    let as_aql: Vec<u64> = QueryExecutor::with_database(&engine, "g".to_string())
                        .execute(&parse(&aql).unwrap())
                        .unwrap()
                        .iter()
                        .map(|v| v.as_u64().unwrap())
                        .collect();
                    if as_aql != got {
                        wrong.push(format!(
                            "seed {seed}: {aql}: {as_aql:?}, the other order {got:?}"
                        ));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} disagreements:\n{}",
            wrong.len(),
            wrong
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
