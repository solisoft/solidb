//! Vector indexes (brute force, quantized and HNSW), the HNSW graph on its
//! own, the result caches, key codec edge cases and the transaction lock
//! manager: the paths the other suites leave out.

use crate::common::create_test_engine;
use serde_json::{json, Value};
use solidb::storage::collection::vector::embed_query_text;
use solidb::storage::hnsw::{Coarse, Graph, Pq, Sq8};
use solidb::storage::index::{
    levenshtein_distance_bounded, ngram_similarity, Index, VectorIndexConfig, VectorMetric,
    VectorQuantization,
};
use solidb::storage::query_cache::{
    extract_collections_from_key, get_query_cache, init_query_cache, invalidate_all, QueryCache,
    QueryCacheConfig,
};
use solidb::storage::semantic_query_cache::{semantic_cache, SemanticCache};
use solidb::storage::vector::{
    cosine_similarity_asymmetric, dot_product_asymmetric, euclidean_distance_asymmetric,
    QuantizedVectors, VectorIndex,
};
use solidb::storage::StorageEngine;
use solidb::transaction::lock_manager::LockManager;
use solidb::transaction::manager::TransactionManager;
use solidb::transaction::{IsolationLevel, TransactionId};
use solidb::DbError;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn config(dim: usize, metric: VectorMetric) -> VectorIndexConfig {
    VectorIndexConfig::new("idx".to_string(), "emb".to_string(), dim).with_metric(metric)
}

/// 10,000 distinct 4-dimensional vectors: enough for the index to build
/// its graph (its threshold).
fn grid(n: usize) -> Vec<(String, Vec<f32>)> {
    (0..n)
        .map(|i| {
            (
                format!("d{i}"),
                vec![
                    (i % 100) as f32,
                    (i / 100) as f32,
                    ((i * 7) % 13) as f32,
                    1.0,
                ],
            )
        })
        .collect()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

// ============================================================================
// Scalar quantization helpers
// ============================================================================

#[test]
fn quantized_vectors_round_trip_and_asymmetric_distances() {
    let mut vectors = HashMap::new();
    vectors.insert("a".to_string(), vec![0.0f32, 0.0]);
    vectors.insert("b".to_string(), vec![1.0f32, 2.0]);
    let mut q = QuantizedVectors::from_full_vectors(&vectors, 2);
    assert_eq!(q.len(), 2);
    assert!(!q.is_empty());
    assert_eq!(q.params().min_vals, vec![0.0, 0.0]);
    assert_eq!(q.params().max_vals, vec![1.0, 2.0]);
    assert_eq!(q.vectors()["a"], vec![0u8, 0]);
    assert_eq!(q.vectors()["b"], vec![255u8, 255]);
    let back = q.dequantize_vector(&q.vectors()["b"].clone());
    assert!(close(back[0], 1.0) && close(back[1], 2.0), "{back:?}");

    let params = q.params().clone();
    let b = q.vectors()["b"].clone();
    assert!(close(
        euclidean_distance_asymmetric(&[0.0, 0.0], &b, &params),
        5f32.sqrt()
    ));
    assert!(close(dot_product_asymmetric(&[1.0, 1.0], &b, &params), 3.0));
    // A zero query has no direction: similarity 0.
    assert_eq!(cosine_similarity_asymmetric(&[0.0, 0.0], &b, &params), 0.0);
    assert!(close(
        cosine_similarity_asymmetric(&[1.0, 2.0], &b, &params),
        1.0
    ));

    // Inserted after the bounds were taken: quantized against them.
    q.insert("c", &[0.5, 1.0]);
    assert_eq!(q.vectors()["c"], vec![127u8, 127]);
    q.remove("a");
    assert_eq!(q.len(), 2);
    assert!(!q.vectors().contains_key("a"));
    q.clear();
    assert!(q.is_empty());

    // Nothing to take bounds from: a unit range.
    let empty = QuantizedVectors::from_pairs(&[], 3);
    assert!(empty.is_empty());
    assert_eq!(empty.params().min_vals, vec![0.0; 3]);
    assert_eq!(empty.params().max_vals, vec![1.0; 3]);
}

// ============================================================================
// VectorIndex without a graph (brute force)
// ============================================================================

#[test]
fn an_index_of_no_dimension_is_refused() {
    let err = VectorIndex::new(config(0, VectorMetric::Cosine))
        .err()
        .expect("dimension 0 must be refused");
    assert!(matches!(err, DbError::BadRequest(_)), "{err:?}");
    assert!(err.to_string().contains("greater than 0"), "{err}");
}

#[test]
fn a_query_of_the_wrong_dimension_is_refused_everywhere() {
    let index = VectorIndex::new(config(3, VectorMetric::Cosine)).unwrap();
    index.insert("a", &[1.0, 0.0, 0.0]).unwrap();
    for err in [
        index.search(&[1.0, 0.0], 1, 10).unwrap_err(),
        index
            .search_filtered(&[1.0], 1, 10, 100, &mut |_| true)
            .unwrap_err(),
        index.similarity("a", &[1.0, 0.0, 0.0, 0.0]).unwrap_err(),
    ] {
        assert!(matches!(err, DbError::BadRequest(_)), "{err:?}");
        assert!(err.to_string().contains("dimension mismatch"), "{err}");
    }
    // Without a graph the filtered walk is not available: the caller
    // filters a plain search.
    assert!(index
        .search_filtered(&[1.0, 0.0, 0.0], 1, 10, 100, &mut |_| true)
        .unwrap()
        .is_none());
}

#[test]
fn brute_force_scores_follow_each_metric() {
    // Dot product: highest first.
    let dot = VectorIndex::new(config(2, VectorMetric::DotProduct)).unwrap();
    dot.insert("x", &[1.0, 0.0]).unwrap();
    dot.insert("y", &[0.0, 1.0]).unwrap();
    dot.insert("z", &[2.0, 0.0]).unwrap();
    let found = dot.search(&[1.0, 0.0], 3, 10).unwrap();
    let keys: Vec<&str> = found.iter().map(|r| r.doc_key.as_str()).collect();
    assert_eq!(keys, ["z", "x", "y"]);
    assert!(close(found[0].score, 2.0) && close(found[2].score, 0.0));
    assert!(close(
        dot.similarity("z", &[1.0, 1.0]).unwrap().unwrap(),
        2.0
    ));
    assert_eq!(dot.similarity("nope", &[1.0, 1.0]).unwrap(), None);
    assert_eq!(dot.better(2.0, 1.0), Ordering::Less);
    assert!(close(dot.exact_score(&[1.0, 2.0], &[3.0, 4.0]), 11.0));

    // Euclidean: nearest first, and an exact distance.
    let l2 = VectorIndex::new(config(2, VectorMetric::Euclidean)).unwrap();
    l2.insert("a", &[0.0, 0.0]).unwrap();
    l2.insert("b", &[3.0, 4.0]).unwrap();
    assert!(close(
        l2.similarity("a", &[3.0, 4.0]).unwrap().unwrap(),
        5.0
    ));
    assert_eq!(l2.better(1.0, 2.0), Ordering::Less);
    assert!(close(l2.exact_score(&[0.0, 0.0], &[3.0, 4.0]), 5.0));
    assert_eq!(l2.rescore_factor(), 4);
    assert_eq!(l2.quantization_type(), VectorQuantization::None);
    assert!(l2.quantization_stats().is_none());
    let stats = l2.stats();
    assert_eq!(stats.indexed_vectors, 2);
    assert_eq!(stats.memory_bytes, 0);
    assert_eq!(stats.compression_ratio, 1.0);
}

#[test]
fn a_quantized_brute_force_index_follows_writes() {
    let index = VectorIndex::new(config(2, VectorMetric::Euclidean)).unwrap();
    index.insert("a", &[0.0, 0.0]).unwrap();
    index.insert("b", &[3.0, 4.0]).unwrap();
    index.insert("c", &[1.0, 1.0]).unwrap();
    assert_eq!(index.quantize().unwrap(), 3);
    assert!(index.is_quantized());
    assert!(!index.graph_is_quantized());
    assert_eq!(index.quantization_type(), VectorQuantization::Scalar);

    // Written after quantization: kept as codes too.
    index.insert("d", &[0.1, 0.1]).unwrap();
    assert!(index.remove("c").unwrap());
    assert_eq!(
        index.insert_many(vec![("e".to_string(), vec![2.9, 3.9])]),
        1
    );
    // Vectors of another dimension are left out of a batch.
    assert_eq!(index.insert_many(vec![("bad".to_string(), vec![1.0])]), 0);

    let near = index.search(&[0.0, 0.0], 2, 10).unwrap();
    let keys: Vec<&str> = near.iter().map(|r| r.doc_key.as_str()).collect();
    assert_eq!(keys, ["a", "d"]);
    assert!(near[0].score < 0.05, "{}", near[0].score);
    assert!(near[0].score <= near[1].score);
    let far = index.search(&[3.0, 4.0], 1, 10).unwrap();
    assert_eq!(far[0].doc_key, "b");

    let stats = index.quantization_stats().expect("quantized");
    assert_eq!(stats.vector_count, 4);
    assert_eq!(stats.memory_bytes, 4 * 2);
    assert_eq!(stats.full_memory_bytes, 4 * 2 * 4);
    assert!(close(stats.compression_ratio, 4.0));
    let s = index.stats();
    assert_eq!(s.quantization, VectorQuantization::Scalar);
    assert_eq!(s.indexed_vectors, 4);
    assert_eq!(s.memory_bytes, 8);

    index.clear();
    assert!(index.is_empty());
    assert!(!index.is_quantized());
    assert!(index.search(&[0.0, 0.0], 5, 10).unwrap().is_empty());
}

#[test]
fn quantized_dot_product_search_ranks_highest_first() {
    let index = VectorIndex::new(config(2, VectorMetric::DotProduct)).unwrap();
    index.insert("x", &[1.0, 0.0]).unwrap();
    index.insert("y", &[0.0, 1.0]).unwrap();
    index.insert("z", &[2.0, 0.0]).unwrap();
    index.quantize().unwrap();
    let found = index.search(&[1.0, 0.0], 3, 10).unwrap();
    let keys: Vec<&str> = found.iter().map(|r| r.doc_key.as_str()).collect();
    assert_eq!(keys, ["z", "x", "y"]);
    assert!(close(found[0].score, 2.0), "{}", found[0].score);
}

#[test]
fn quantization_without_a_graph_and_back() {
    let index = VectorIndex::new(config(2, VectorMetric::Cosine)).unwrap();
    // Nothing to take bounds from yet.
    assert_eq!(index.quantize().unwrap(), 0);
    assert!(!index.is_quantized());
    index.insert("a", &[1.0, 0.0]).unwrap();
    assert_eq!(index.quantize().unwrap(), 1);
    assert!(index.is_quantized());
    // `None` is a dequantize.
    assert_eq!(index.quantize_as(VectorQuantization::None).unwrap(), 0);
    assert!(!index.is_quantized());
    // Binary waits for the graph: nothing quantized, but it is what a
    // save records.
    assert_eq!(index.quantize_as(VectorQuantization::Binary).unwrap(), 0);
    assert_eq!(index.quantization_type(), VectorQuantization::None);
    let loaded = VectorIndex::deserialize(&index.serialize().unwrap()).unwrap();
    assert_eq!(loaded.config().quantization, VectorQuantization::Binary);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded.rescore_factor(), 4);
}

#[test]
fn unreadable_index_bytes_are_refused() {
    for bytes in [
        b"\xffSVIDX6\x00garbage".to_vec(),
        b"\xffSVIDX5\x00garbage".to_vec(),
        b"\xffSVIDX4\x00garbage".to_vec(),
        vec![1u8, 2, 3],
    ] {
        let err = VectorIndex::deserialize(&bytes).err().expect("refused");
        assert!(
            err.to_string().contains("Deserialization error"),
            "{bytes:?}: {err}"
        );
    }
    // The streaming reader: too short for its marker, an unknown marker,
    // and a known one followed by nothing it can read.
    let short = VectorIndex::deserialize_from(&b"abc"[..]).err().unwrap();
    assert!(
        short.to_string().contains("Deserialization error"),
        "{short}"
    );
    let unknown = VectorIndex::deserialize_from(&b"\xffSVIDX9\x00rest"[..])
        .err()
        .unwrap();
    assert!(unknown.to_string().contains("not a V5 or V6"), "{unknown}");
    for marker in [&b"\xffSVIDX5\x00"[..], &b"\xffSVIDX6\x00"[..]] {
        let mut bytes = marker.to_vec();
        bytes.extend_from_slice(b"xy");
        let err = VectorIndex::deserialize_from(&bytes[..]).err().unwrap();
        assert!(err.to_string().contains("Deserialization error"), "{err}");
    }
}

// ============================================================================
// VectorIndex with a graph
// ============================================================================

#[test]
fn a_euclidean_graph_index_searches_filters_grows_and_saves() {
    let index = VectorIndex::new(
        config(4, VectorMetric::Euclidean)
            .with_m(8)
            .with_ef_construction(32),
    )
    .unwrap();
    assert_eq!(index.config().m, 8);
    assert_eq!(index.config().ef_construction, 32);
    let data = grid(10_000);
    assert_eq!(index.insert_many(data.clone()), 10_000);
    assert!(index.is_hnsw_active());
    assert_eq!(index.len(), 10_000);

    let (key, v) = &data[4242];
    let found = index.search(v, 3, 128).unwrap();
    assert_eq!(&found[0].doc_key, key);
    assert!(found[0].score < 1e-3, "{}", found[0].score);
    assert!(found.windows(2).all(|w| w[0].score <= w[1].score));

    // The filter is followed in the walk: what comes back passes it.
    let mut asked = 0;
    let filtered = index
        .search_filtered(v, 5, 64, 10_000, &mut |k: &str| {
            asked += 1;
            k.ends_with('7')
        })
        .unwrap()
        .expect("the index has a graph");
    assert!(asked > 0);
    assert_eq!(filtered.len(), 5);
    assert!(filtered.iter().all(|r| r.doc_key.ends_with('7')));
    assert!(filtered.windows(2).all(|w| w[0].score <= w[1].score));

    // A batch once the graph exists: each one linked in.
    let more = vec![
        ("extra1".to_string(), vec![500.0, 500.0, 500.0, 1.0]),
        ("extra2".to_string(), vec![-500.0, -500.0, -500.0, 1.0]),
    ];
    assert_eq!(index.insert_many(more), 2);
    assert_eq!(index.len(), 10_002);
    let far = index.search(&[499.0, 499.0, 499.0, 1.0], 1, 64).unwrap();
    assert_eq!(far[0].doc_key, "extra1");

    // Saved and read back as a stream.
    let bytes = index.serialize().unwrap();
    let loaded = VectorIndex::deserialize_from(&bytes[..]).unwrap();
    assert_eq!(loaded.len(), 10_002);
    assert!(loaded.is_hnsw_active());
    assert_eq!(loaded.search(v, 1, 128).unwrap()[0].doc_key, *key);

    // Quantized graph: a byte a dimension.
    assert_eq!(index.quantize().unwrap(), 10_002);
    assert!(index.graph_is_quantized());
    let stats = index.quantization_stats().unwrap();
    assert_eq!(stats.vector_count, 10_002);
    assert_eq!(stats.memory_bytes, 10_002 * 4);
    assert!(close(stats.compression_ratio, 4.0));
    index.dequantize();
    assert!(!index.graph_is_quantized());
    assert_eq!(index.quantization_type(), VectorQuantization::None);
}

#[test]
fn a_dot_product_graph_index_reports_dot_products() {
    let index = VectorIndex::new(
        config(4, VectorMetric::DotProduct)
            .with_m(8)
            .with_ef_construction(32),
    )
    .unwrap();
    index.insert_many(grid(10_000));
    assert!(index.is_hnsw_active());
    let q = [1.0, 0.0, 0.0, 0.0];
    let found = index.search(&q, 3, 200).unwrap();
    assert_eq!(found.len(), 3);
    // The largest first coordinate in the grid is 99.
    assert!(close(found[0].score, 99.0), "{:?}", found[0]);
    assert!(found.windows(2).all(|w| w[0].score >= w[1].score));
    let filtered = index
        .search_filtered(&q, 2, 200, 10_000, &mut |k: &str| k.starts_with("d1"))
        .unwrap()
        .unwrap();
    assert!(filtered.iter().all(|r| r.doc_key.starts_with("d1")));
    assert!(filtered.iter().all(|r| r.score > 0.0), "{filtered:?}");
}

#[test]
fn codes_taken_before_the_graph_carry_into_it() {
    let index = VectorIndex::new(
        config(4, VectorMetric::Cosine)
            .with_m(8)
            .with_ef_construction(32),
    )
    .unwrap();
    let data = grid(10_000);
    index.insert_many(data[..100].to_vec());
    assert_eq!(index.quantize().unwrap(), 100);
    assert!(!index.is_hnsw_active());
    // Past the threshold the graph is built, and quantized as the index
    // was, though its target was never set to scalar.
    index.insert_many(data[100..].to_vec());
    assert!(index.is_hnsw_active());
    assert!(index.graph_is_quantized());
    assert_eq!(index.quantization_type(), VectorQuantization::Scalar);
    assert_eq!(index.len(), 10_000);
}

// ============================================================================
// The HNSW graph on its own
// ============================================================================

#[test]
fn an_empty_graph_finds_nothing() {
    let mut g = Graph::new(3, VectorMetric::Euclidean, 4, 16);
    assert!(g.is_empty());
    assert!(g.search(&[0.0, 0.0, 0.0], 3, 10).is_empty());
    assert!(g
        .search_filtered(&[0.0, 0.0, 0.0], 3, 10, 100, &mut |_| true)
        .is_empty());
    // A vector of another dimension is not inserted.
    g.insert("bad", &[1.0, 2.0]);
    assert!(g.is_empty());
    assert!(!g.contains("bad"));
}

#[test]
fn a_small_euclidean_graph_answers_and_survives_removals() {
    let mut g = Graph::new(3, VectorMetric::Euclidean, 4, 16);
    g.insert("a", &[0.0, 0.0, 0.0]);
    g.insert("b", &[1.0, 0.0, 0.0]);
    g.insert("c", &[0.0, 5.0, 0.0]);
    // Re-inserting a key replaces its node.
    g.insert("c", &[0.0, 4.0, 0.0]);
    assert_eq!(g.len(), 3);
    assert!(!g.is_empty());
    assert!(g.search(&[1.0, 0.0], 1, 10).is_empty(), "wrong dimension");
    assert!(g
        .search_filtered(&[0.0, 0.0, 0.0], 0, 10, 100, &mut |_| true)
        .is_empty());
    let found = g.search(&[0.9, 0.0, 0.0], 1, 10);
    assert_eq!(found[0].0, "b");
    assert!(close(found[0].1, 0.1), "{found:?}");
    let c = g.search(&[0.0, 4.0, 0.0], 1, 10);
    assert_eq!(c[0].0, "c");
    assert!(close(c[0].1, 0.0));

    // Removing every node, the entry among them, leaves a graph that
    // still answers until it is empty.
    for (gone, left) in [("a", 2usize), ("b", 1), ("c", 0)] {
        g.remove(gone);
        assert!(!g.contains(gone));
        assert_eq!(g.len(), left);
        let found = g.search(&[0.0, 0.0, 0.0], 3, 10);
        assert_eq!(found.len(), left, "after removing {gone}");
        assert!(found.iter().all(|(k, _)| k != gone));
    }
    assert!(g.is_empty());
    g.remove("never-there");
    assert!(g.is_empty());
}

#[test]
fn a_zero_vector_in_a_cosine_graph_is_kept_as_zeros() {
    let mut g = Graph::new(2, VectorMetric::Cosine, 4, 16);
    g.insert("z", &[0.0, 0.0]);
    g.insert("x", &[2.0, 0.0]);
    let found = g.search(&[1.0, 0.0], 2, 10);
    assert_eq!(found[0].0, "x");
    assert!(close(found[0].1, 0.0));
    assert_eq!(found[1].0, "z");
    assert!(close(found[1].1, 1.0), "{found:?}");
    assert_eq!(g.vector_of("z").unwrap().to_vec(), vec![0.0, 0.0]);
}

#[test]
fn a_dot_product_graph_ranks_and_quantizes_every_way() {
    let mut vectors = HashMap::new();
    vectors.insert("p".to_string(), vec![1.0f32, 0.0, 0.0]);
    vectors.insert("q".to_string(), vec![3.0f32, 0.0, 0.0]);
    vectors.insert("r".to_string(), vec![0.0f32, 1.0, 0.0]);
    let mut g = Graph::build(3, VectorMetric::DotProduct, 4, 16, &vectors, 2);
    let order = |g: &Graph| -> Vec<String> {
        g.search(&[1.0, 0.0, 0.0], 3, 10)
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    };
    let found = g.search(&[1.0, 0.0, 0.0], 3, 10);
    assert_eq!(order(&g), ["q", "p", "r"]);
    assert!(
        close(found[0].1, -3.0) && close(found[2].1, 0.0),
        "{found:?}"
    );

    // A byte a dimension, the dot product read from the codes.
    g.quantize(8);
    assert!(g.is_quantized());
    assert_eq!(g.sq().unwrap().bits, 8);
    assert_eq!(order(&g)[0], "q");
    // Asked again: nothing to do.
    g.quantize(8);
    assert_eq!(g.sq().unwrap().bits, 8);
    // One bit a dimension (three dimensions: one byte a node).
    g.quantize(1);
    assert_eq!(g.sq().unwrap().bits, 1);
    assert_eq!(g.sq().unwrap().bytes_per_node(3), 1);
    assert!(g.coarse().is_some());
    // Product quantization, twice.
    g.quantize_pq(1);
    assert!(g.pq().is_some());
    let pq = g.pq().unwrap().clone();
    g.quantize_pq(1);
    assert_eq!(g.pq().unwrap(), &pq);
    assert_eq!(g.search(&[1.0, 0.0, 0.0], 3, 10).len(), 3);
    // And back to f32.
    g.dequantize();
    assert!(!g.is_quantized());
    assert_eq!(order(&g)[0], "q");
    assert_eq!(g.len(), 3);
}

#[test]
fn an_empty_graph_quantizes_and_then_takes_vectors() {
    let mut g = Graph::new(2, VectorMetric::Euclidean, 4, 16);
    g.quantize(8);
    assert!(g.is_quantized());
    let sq = g.sq().unwrap();
    assert_eq!(sq.min, vec![0.0, 0.0]);
    assert!(sq.codes.is_empty());
    g.insert("a", &[0.0, 0.0]);
    g.insert("b", &[0.0, 0.0]);
    assert_eq!(g.len(), 2);
    assert_eq!(g.search(&[0.0, 0.0], 2, 10).len(), 2);
}

#[test]
fn restores_that_do_not_match_the_nodes_change_nothing() {
    let mut vectors = HashMap::new();
    for i in 0..20 {
        vectors.insert(format!("k{i}"), vec![i as f32, 1.0, 0.5, -1.0]);
    }
    let mut g = Graph::build(4, VectorMetric::Euclidean, 4, 16, &vectors, 1);
    let before = g.search(&[3.0, 1.0, 0.5, -1.0], 1, 10);
    assert_eq!(before[0].0, "k3");

    assert!(!g.restore_arena(vec![1.0]));
    assert!(!g.restore_pq(Pq::default()));
    assert!(!g.restore_pq(Pq {
        sub: 4,
        k: 1,
        centroids: vec![0.0; 4],
        codes: vec![0; 3],
    }));
    assert!(!g.restore_sq(Sq8 {
        bits: 3,
        ..Sq8::default()
    }));
    assert!(!g.restore_sq(Sq8 {
        min: vec![0.0; 4],
        step: vec![1.0; 4],
        codes: vec![0; 5],
        bits: 8,
    }));
    assert!(!g.restore_coarse(Coarse::default()));
    assert!(!g.restore_coarse(Coarse {
        k: 2,
        centroids: vec![0.0; 8],
        ids: vec![5; 20],
    }));
    assert!(!g.is_quantized());
    assert!(g.coarse().is_none());
    assert_eq!(g.search(&[3.0, 1.0, 0.5, -1.0], 1, 10), before);

    // The arena it gave restores it as it was.
    let arena = g.arena().to_vec();
    assert!(g.restore_arena(arena));
    assert_eq!(g.len(), 20);
    assert_eq!(g.search(&[3.0, 1.0, 0.5, -1.0], 1, 10), before);
}

// ============================================================================
// Vector indexes of a collection
// ============================================================================

fn collection_with_docs(
    engine: &StorageEngine,
    name: &str,
    docs: Vec<Value>,
) -> solidb::storage::Collection {
    engine.create_collection(name.to_string(), None).unwrap();
    let coll = engine.get_collection(name).unwrap();
    for d in docs {
        coll.insert(d).unwrap();
    }
    coll
}

#[test]
fn collection_vector_search_edges() {
    let (engine, _tmp) = create_test_engine();
    let docs = (0..40)
        .map(|i| {
            json!({
                "_key": format!("d{i}"),
                "emb": [i as f64, 0.0],
                "tag": if i >= 35 { "rare" } else { "common" },
            })
        })
        .collect();
    let coll = collection_with_docs(&engine, "items", docs);
    coll.create_vector_index(config(2, VectorMetric::Euclidean))
        .unwrap();

    // `vector_similarity`: every vector, nearest first.
    let sims = coll.vector_similarity("idx", vec![0.0, 0.0]).unwrap();
    assert_eq!(sims.len(), 40);
    assert_eq!(sims[0], ("d0".to_string(), 0.0));
    assert!(close(sims[39].1, 39.0));

    // k = 0 asks for nothing.
    let filter = serde_json::Map::new();
    assert!(coll
        .vector_search_filtered("idx", &[0.0, 0.0], 0, 4, None, &filter)
        .unwrap()
        .is_empty());

    // A filter only the furthest documents pass: the search widens until
    // it finds them.
    let mut rare = serde_json::Map::new();
    rare.insert("tag".to_string(), json!("rare"));
    let found = coll
        .vector_search_filtered("idx", &[0.0, 0.0], 3, 1, None, &rare)
        .unwrap();
    let keys: Vec<&str> = found
        .iter()
        .map(|(d, _)| d["_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["d35", "d36", "d37"]);
    assert!(found.iter().all(|(d, _)| d["tag"] == "rare"));
    assert!(close(found[0].1, 35.0));
    // Fewer pass than asked: all of them, no more.
    let all = coll
        .vector_search_filtered("idx", &[0.0, 0.0], 10, 1, None, &rare)
        .unwrap();
    assert_eq!(all.len(), 5);

    // `None` is not a quantization; dequantize removes one.
    let err = coll
        .quantize_vector_index("idx", VectorQuantization::None)
        .unwrap_err();
    assert!(err.to_string().contains("dequantize"), "{err}");
    let stats = coll
        .quantize_vector_index("idx", VectorQuantization::Scalar)
        .unwrap();
    assert_eq!(stats.vectors_quantized, 40);
    assert!(stats.compressed_size < stats.original_size);
    coll.dequantize_vector_index("idx").unwrap();
    assert!(!coll.get_vector_index("idx").unwrap().is_quantized());
}

#[test]
fn quantizing_an_empty_index_reports_nothing_quantized() {
    let (engine, _tmp) = create_test_engine();
    let coll = collection_with_docs(&engine, "empty", vec![]);
    coll.create_vector_index(config(3, VectorMetric::Cosine))
        .unwrap();
    let stats = coll
        .quantize_vector_index("idx", VectorQuantization::Scalar)
        .unwrap();
    assert_eq!(stats.type_, VectorQuantization::Scalar);
    assert_eq!(stats.vectors_quantized, 0);
    assert_eq!(stats.original_size, 0);
    assert_eq!(stats.compression_ratio, 1.0);
    // The quantization asked for is recorded on the index.
    let listed = coll.list_vector_indexes();
    assert_eq!(listed[0].quantization, VectorQuantization::Scalar);
}

#[test]
fn a_multivector_search_for_nothing_returns_nothing() {
    let (engine, _tmp) = create_test_engine();
    let coll = collection_with_docs(
        &engine,
        "mv",
        vec![
            json!({"_key": "a", "kind": "x", "tokens": [[1.0, 0.0], [0.0, 1.0]]}),
            json!({"_key": "b", "kind": "y", "tokens": [[0.9, 0.1]]}),
        ],
    );
    coll.create_vector_index(
        VectorIndexConfig::new("mv".to_string(), "tokens".to_string(), 2).with_multivector(true),
    )
    .unwrap();
    assert!(coll
        .vector_search("mv", &[1.0, 0.0], 0, None)
        .unwrap()
        .is_empty());
    let found = coll.vector_search("mv", &[1.0, 0.0], 1, None).unwrap();
    assert_eq!(found[0].doc_key, "a");
    // A filter on a multivector index is checked document by document.
    let mut filter = serde_json::Map::new();
    filter.insert("kind".to_string(), json!("x"));
    let filtered = coll
        .vector_search_filtered("mv", &[1.0, 0.0], 1, 2, None, &filter)
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].0["_key"], "a");
}

#[test]
fn an_index_not_loaded_since_a_restart_lists_no_vectors_until_read() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    {
        let engine = StorageEngine::new(&path).unwrap();
        let coll = collection_with_docs(
            &engine,
            "docs",
            vec![
                json!({"_key": "a", "emb": [1.0, 0.0]}),
                json!({"_key": "b", "emb": [0.0, 1.0]}),
            ],
        );
        coll.create_vector_index(config(2, VectorMetric::Cosine))
            .unwrap();
        assert_eq!(coll.list_vector_indexes()[0].indexed_vectors, 2);
    }
    let engine = StorageEngine::new(&path).unwrap();
    let coll = engine.get_collection("docs").unwrap();
    let listed = coll.list_vector_indexes();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "idx");
    assert_eq!(listed[0].indexed_vectors, 0, "not loaded yet");
    assert_eq!(coll.get_vector_index("idx").unwrap().len(), 2);
    assert_eq!(coll.list_vector_indexes()[0].indexed_vectors, 2);
}

#[test]
fn embedding_markers_are_kept_once_listed_counted_and_cleared() {
    let (engine, _tmp) = create_test_engine();
    let coll = collection_with_docs(&engine, "texts", vec![]);
    // Created before any document: nothing is embedded at creation.
    coll.create_vector_index(
        config(3, VectorMetric::Cosine).with_embedding_source("body".to_string()),
    )
    .unwrap();
    for k in ["a", "b", "c"] {
        coll.insert(json!({"_key": k, "body": format!("text {k}")}))
            .unwrap();
    }
    // Blank text awaits nothing.
    coll.insert(json!({"_key": "blank", "body": "   "}))
        .unwrap();
    assert!(coll.is_embed_pending("idx", "a"));
    assert!(!coll.is_embed_pending("idx", "blank"));
    assert_eq!(coll.count_embed_pending(), 3);
    // Marked again: still one marker.
    coll.mark_embed_pending("idx", "a");
    assert_eq!(coll.count_embed_pending(), 3);
    // Bounded listing.
    assert_eq!(coll.list_embed_pending("idx", 2), ["a", "b"]);
    assert_eq!(coll.list_embed_pending("idx", 10), ["a", "b", "c"]);
    assert!(coll.list_embed_pending("other", 10).is_empty());

    // A vector arriving clears the marker; so does a delete.
    coll.update("a", json!({"emb": [1.0, 0.0, 0.0]})).unwrap();
    assert!(!coll.is_embed_pending("idx", "a"));
    coll.delete("b").unwrap();
    assert!(!coll.is_embed_pending("idx", "b"));
    // The text going away clears it too.
    coll.update("c", json!({"body": ""})).unwrap();
    assert!(!coll.is_embed_pending("idx", "c"));
    assert_eq!(coll.count_embed_pending(), 0);
    // Clearing what is not there is harmless.
    coll.clear_embed_pending("idx", "c");
    assert_eq!(coll.count_embed_pending(), 0);
    assert_eq!(coll.get_vector_index("idx").unwrap().len(), 1);
}

/// Documents with text and no vector, present when an auto-embedding index
/// is created: their embeddings are asked of the provider in one batch.
/// Whatever the provider answers here (nothing listens, or a model whose
/// vectors are not 3-dimensional), none fits the index: it is created with
/// the documents that carry a vector, and the others are left out.
#[test]
fn an_index_built_over_texts_keeps_only_vectors_that_fit() {
    let (engine, _tmp) = create_test_engine();
    let coll = collection_with_docs(
        &engine,
        "texts",
        vec![
            json!({"_key": "t1", "body": "hello"}),
            json!({"_key": "t2", "body": "world"}),
            json!({"_key": "v", "emb": [1.0, 0.0, 0.0]}),
        ],
    );
    let stats = coll
        .create_vector_index(
            config(3, VectorMetric::Cosine)
                .with_embedding_source("body".to_string())
                .with_embedding_provider("ollama".to_string())
                .with_embedding_model("nomic-embed-text".to_string()),
        )
        .unwrap();
    assert_eq!(stats.indexed_vectors, 1);
    let index = coll.get_vector_index("idx").unwrap();
    assert!(index.contains("v"));
    assert!(!index.contains("t1"));

    // A search by text needs a provider configured for the database: none
    // is, so it is refused before any request.
    if std::env::var("OPENAI_API_KEY").is_err() {
        let cfg = config(3, VectorMetric::Cosine).with_embedding_source("body".to_string());
        let err = embed_query_text(&engine, "_system", &cfg, "hi").unwrap_err();
        assert!(err.to_string().contains("OPENAI_API_KEY"), "{err}");
    }
}

// ============================================================================
// Result caches
// ============================================================================

#[test]
fn a_semantic_cache_serves_near_queries_until_cleared() {
    let cache = SemanticCache::new(true, 0.9, Duration::from_secs(60), 2);
    assert!(cache.enabled());
    cache.put("db", "alice", vec![1.0, 0.0], json!("first"));
    assert_eq!(
        cache.get("db", "alice", &[0.99, 0.05]),
        Some(json!("first"))
    );
    // Another principal, another database: not shared.
    assert_eq!(cache.get("db", "bob", &[1.0, 0.0]), None);
    assert_eq!(cache.get("other", "alice", &[1.0, 0.0]), None);
    // Bounded: the oldest goes first.
    cache.put("db", "alice", vec![0.0, 1.0], json!("second"));
    cache.put("db", "alice", vec![-1.0, 0.0], json!("third"));
    assert_eq!(cache.get("db", "alice", &[1.0, 0.0]), None);
    assert_eq!(cache.get("db", "alice", &[0.0, 1.0]), Some(json!("second")));
    cache.clear();
    assert_eq!(cache.get("db", "alice", &[0.0, 1.0]), None);

    // The process-wide one is off unless the environment turns it on.
    let global = semantic_cache();
    if std::env::var("SEMANTIC_CACHE_ENABLED").is_err() {
        assert!(!global.enabled());
        global.put("db", "alice", vec![1.0], json!("x"));
        assert_eq!(global.get("db", "alice", &[1.0]), None);
    }
    assert!(std::ptr::eq(global, semantic_cache()));
}

#[test]
fn a_query_cache_built_from_a_config() {
    let default = QueryCacheConfig::default();
    assert_eq!(default.max_entries, 1_000);
    assert_eq!(default.ttl_secs, 60);
    let cache = QueryCache::with_config(&QueryCacheConfig {
        max_entries: 10,
        ttl_secs: 60,
        max_bytes: 1 << 20,
    });
    cache.put("db/users:1".to_string(), vec![json!(1)]);
    assert_eq!(cache.get("db/users:1").unwrap().as_slice(), &[json!(1)]);
    cache.invalidate_all();
    assert!(cache.get("db/users:1").is_none());

    // Keys without collections name none.
    assert!(extract_collections_from_key("no-slash").is_empty());
    assert!(extract_collections_from_key("db/no-colon").is_empty());
    assert!(extract_collections_from_key("db/:hash").is_empty());
    assert_eq!(extract_collections_from_key("db/a,b:hash"), ["a", "b"]);

    // The process-wide cache: set up once, emptied whole.
    init_query_cache(&QueryCacheConfig::default());
    let global = get_query_cache();
    let key = "vector_coverage_db/vector_coverage_coll:h".to_string();
    global.put(key.clone(), vec![json!("row")]);
    invalidate_all();
    assert!(global.get(&key).is_none());
}

// ============================================================================
// Index helpers, key codec and geo parsing
// ============================================================================

#[test]
fn index_helper_edges() {
    assert_eq!(levenshtein_distance_bounded("", "abc"), Some(3));
    assert_eq!(levenshtein_distance_bounded("abc", ""), Some(3));
    assert_eq!(ngram_similarity(&[], &["ab".to_string()]), 0.0);
    assert_eq!(ngram_similarity(&[], &[]), 1.0);
    // An index saved with a single `field` reads as a list of one.
    let index: Index = serde_json::from_value(json!({
        "name": "by_age",
        "field": "age",
        "index_type": "Persistent",
        "unique": false
    }))
    .unwrap();
    assert_eq!(index.fields, ["age"]);
    assert!(index.sparse);
    assert_eq!(index.codec, 1);
}

#[test]
fn malformed_keys_do_not_decode() {
    use solidb::storage::codec::{decode_key, encode_key, v1_key_differs};
    // An object whose keys are not closed by 00.
    assert_eq!(decode_key(&[0x06, 0x01, b'a', 0x00, 0x02]), None);
    // An object whose values are not closed by 00.
    assert_eq!(
        decode_key(&[0x06, 0x01, b'a', 0x00, 0x00, 0x01, 0x07]),
        None
    );
    // The same, closed: `{"a": null}`.
    assert_eq!(
        decode_key(&[0x06, 0x01, b'a', 0x00, 0x00, 0x01, 0x00]),
        Some(json!({"a": null}))
    );
    // An escape no text has.
    assert_eq!(decode_key(&[0x04, 0x01, 0x05, 0x00]), None);
    // A tag no key has.
    assert_eq!(decode_key(&[0x09]), None);
    let obj = json!({"x": [true, "y", null]});
    assert_eq!(decode_key(&encode_key(&obj)), Some(obj));
    // Null and booleans are written the same by both codec versions.
    assert!(!v1_key_differs(&[0x01]));
    assert!(!v1_key_differs(&[0x02, 0x01]));
    assert!(v1_key_differs(&[0x05, 0x00]));
}

#[test]
fn geo_points_from_every_spelling() {
    use solidb::storage::geo::point_in_polygon;
    use solidb::storage::GeoPoint;
    // A GeoJSON point without usable coordinates falls back to lat/lng.
    let p = GeoPoint::from_value_lonlat(&json!({
        "type": "Point", "coordinates": [1.0], "lat": 10.0, "lng": 20.0
    }))
    .unwrap();
    assert_eq!((p.lat, p.lon), (10.0, 20.0));
    let p = GeoPoint::from_value_lonlat(&json!({"latitude": 1.5, "longitude": 2.5})).unwrap();
    assert_eq!((p.lat, p.lon), (1.5, 2.5));
    assert!(GeoPoint::from_value_lonlat(&json!({"lat": 1.0, "lon": "east"})).is_none());
    // Fewer than three corners enclose nothing.
    assert!(!point_in_polygon(0.0, 0.0, &[(0.0, 0.0), (1.0, 1.0)]));
    assert!(point_in_polygon(
        0.5,
        0.5,
        &[(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0)]
    ));
}

// ============================================================================
// Transactions: lock manager and manager
// ============================================================================

#[test]
fn a_lock_holder_reads_its_own_key_and_others_are_refused() {
    let lm = LockManager::default();
    let (t1, t2) = (TransactionId::new(), TransactionId::new());
    lm.acquire_exclusive(t1, "db", "c", "k").unwrap();
    // Its own exclusive lock covers a read.
    lm.acquire_shared(t1, "db", "c", "k").unwrap();
    assert_eq!(
        lm.get_locked_keys(t1),
        [("db".to_string(), "c".to_string(), "k".to_string())]
    );
    // Outside a multi-threaded runtime nobody waits: refused at once.
    let err = lm.acquire_shared(t2, "db", "c", "k").unwrap_err();
    assert!(matches!(err, DbError::TransactionConflict(_)), "{err:?}");
    assert!(err.to_string().contains("locked by transaction"), "{err}");
    let err = lm.upgrade_to_exclusive(t2, "db", "c", "k").unwrap_err();
    assert!(matches!(err, DbError::TransactionConflict(_)), "{err:?}");
    lm.release_locks(t1);
    assert!(lm.get_locked_keys(t1).is_empty());
    lm.acquire_shared(t2, "db", "c", "k").unwrap();
    lm.upgrade_to_exclusive(t2, "db", "c", "k").unwrap();
    assert_eq!(lm.get_locked_keys(t2).len(), 1);
    // Releasing what is not held is harmless.
    lm.release_locks(t1);
}

#[test]
fn two_waiters_for_a_held_lock_both_give_up() {
    if std::env::var("SOLIDB_TX_LOCK_WAIT_MS").is_ok() {
        return; // the wait is configured elsewhere
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    let lm = Arc::new(LockManager::new());
    let holder = TransactionId::new();
    lm.acquire_exclusive(holder, "db", "c", "hot").unwrap();
    let results = rt.block_on(async {
        let mut handles = Vec::new();
        for delay in [0u64, 30] {
            let lm = lm.clone();
            handles.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let started = std::time::Instant::now();
                let r = lm.acquire_exclusive(TransactionId::new(), "db", "c", "hot");
                (r, started.elapsed())
            }));
        }
        let mut out = Vec::new();
        for h in handles {
            out.push(h.await.unwrap());
        }
        out
    });
    for (r, waited) in results {
        let err = r.unwrap_err();
        assert!(matches!(err, DbError::TransactionConflict(_)), "{err:?}");
        assert!(err.to_string().contains("waited"), "{err}");
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
    }
    // The holder still holds it, and gets it again at once.
    lm.acquire_exclusive(holder, "db", "c", "hot").unwrap();
}

#[test]
fn a_transaction_prepared_twice_is_refused_the_second_time() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mgr = TransactionManager::new(tmp.path().join("tx.wal")).unwrap();
    let tx = mgr.begin(IsolationLevel::ReadCommitted).unwrap();
    let (ops, sync) = mgr.prepare_commit(tx).unwrap();
    assert!(ops.is_empty());
    assert!(sync, "read committed is synced");
    let err = mgr.prepare_commit(tx).unwrap_err();
    assert!(matches!(err, DbError::TransactionConflict(_)), "{err:?}");
    assert!(err.to_string().contains("not active"), "{err}");
    assert!(err.to_string().contains("Preparing"), "{err}");
    let shown = format!("{mgr:?}");
    assert!(shown.contains("TransactionManager"), "{shown}");
    assert!(shown.contains("active_count"), "{shown}");
}
