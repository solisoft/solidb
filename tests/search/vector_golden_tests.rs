//! A vector index persisted by this version is kept in the repository and
//! read back by every later one (card #1185). The HNSW graph draws its
//! levels at random, so the bytes are not compared: the golden file is the
//! index as one build wrote it, and it must still load, hold its vectors
//! and find the nearest ones. `SOLIDB_UPDATE_GOLDEN=1` writes it again; do
//! that only when the format changes on purpose, keeping the old file's
//! reader.

use serde_json::json;
use solidb::storage::{VectorIndex, VectorIndexConfig};
use std::path::Path;

const DIM: usize = 4;

/// A vector of its own for each `i` (xorshift from `i`): no two alike, so
/// the nearest one is one vector, not a tie.
fn vector(i: usize) -> Vec<f32> {
    let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..DIM)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % 10_000) as f32 / 10_000.0 - 0.5
        })
        .collect()
}

fn dist(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// The distance from `query` to its nearest stored vector.
fn nearest(query: &[f32], n: usize) -> f32 {
    (0..n)
        .map(|i| dist(&vector(i), query))
        .fold(f32::MAX, f32::min)
}

#[test]
fn a_persisted_vector_index_still_loads_and_finds_the_nearest() {
    const N: usize = 300;
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/vector_index.hex");
    if std::env::var_os("SOLIDB_UPDATE_GOLDEN").is_some() || !path.exists() {
        let config: VectorIndexConfig = serde_json::from_value(json!({
            "name": "emb", "field": "e", "dimension": DIM, "metric": "Euclidean"
        }))
        .unwrap();
        let index = VectorIndex::new(config).unwrap();
        for i in 0..N {
            index.insert(&format!("d{i}"), &vector(i)).unwrap();
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            solidb_types::golden::to_hex(&index.serialize().unwrap()),
        )
        .unwrap();
    }
    let bytes = solidb_types::golden::from_hex(&std::fs::read_to_string(&path).unwrap());
    let index = VectorIndex::deserialize(&bytes).expect("the golden index loads");
    let mut found = 0;
    for q in 0..40 {
        let query = vector(q * 7 + 1000);
        let hits = index.search(&query, 1, 64).unwrap();
        let hit: usize = hits[0].doc_key[1..].parse().unwrap();
        if (dist(&vector(hit), &query) - nearest(&query, N)).abs() < 1e-6 {
            found += 1;
        }
    }
    assert!(found >= 38, "the nearest found for {found} of 40 queries");
}
