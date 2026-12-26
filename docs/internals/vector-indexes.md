# Vector Indexes & the HNSW Graph

`storage/hnsw.rs` holds the graph: nodes numbered `u32`, links as numbers,
vectors in one arena (normalised for cosine, so a distance is `1 - dot`),
removed nodes marked and skipped, a visited set reused per thread. Links
are chosen with the HNSW paper's heuristic (`Graph::select`): taking the M
nearest cut clustered data into islands (card #979). A whole index is
built on several threads (`Graph::build`, a lock per node's links). The
index saves the graph behind `FORMAT_V4` (`storage/vector.rs`); the arena
and the key-to-number map are not saved but rebuilt from the index's
vectors (`Graph::restore`). A graph saved by 2.14.0 or earlier
(`LegacyGraph`, keyed by strings, field order fixed by bincode) is
renumbered at load (`Graph::from_legacy`). A change to what is saved needs
a new marker, and the older ones kept readable.

## Persistence & Locking

Once an index has a graph, the graph's arena is the only store of its
vectors (`VectorIndex::vectors` is then empty; `get_with` reads either):
a cosine index gives its vectors back normalised, which changes no cosine
score. Locks are taken `vectors`, `quantized_vectors`, `hnsw_graph`, in
that order. An index is saved as `FORMAT_V6` (the arena, or a quantized graph's codes, beside the graph)
in pieces of 256 KB, 16 MB through 3.11.1 (`vec_chunk:<len>:<name>:<generation>:<n>`), then the
header `vec_data:<name>` that names the generation, then the older pieces
are deleted, so that a crash leaves the header on a whole generation; it
is read piece by piece (`VectorIndex::deserialize_from`). A value of
`vec_data:` without the header is an index saved whole (2.14.x).

## Quantization

Scalar quantization (card #996) lives in the graph: `Graph::quantize`
replaces the f32 arena with one byte a dimension (`hnsw::Sq8`, per-dimension
`min` and `step` over the prepared vectors, frozen; a later vector is
clamped), and the walk computes its distances on the codes
(`Sq8::distance`, no decode buffer). The index then keeps no f32 copy:
`QuantizedVectors` only serves the brute-force search below the graph
threshold, and is dropped when the graph is built or loaded (an index
quantized before 2.16 had both, the graph never reading its codes). An
index whose config says `scalar` quantizes at creation and when its graph
is built, so every node builds the same one. What a quantized graph finds
is re-scored against the vectors read from the documents
(`Collection::rescored`, `VectorIndex::rescore_factor` candidates a
result: 4 scalar, 20 PQ and binary, measured in its doc comment) in
`vector_search` and `filtered_walk`, so a search reports exact scores.

Product quantization (card #1000, `hnsw::Pq`) cuts a vector into
sub-vectors of 4 dimensions (`pq_sub_for`) and keeps for each the byte of
its nearest of 256 centroids, trained by k-means on a sample of the live
vectors taken in key order (same documents, same codebooks on every node);
the walk sums over the code's centroids. It encodes the **residual** from
the node's nearest of 256 coarse centroids (`hnsw::Coarse`, card #1008):
codes of the whole vector spent their bytes on the cluster and could not
tell its members apart, recall@10 0.598 at 1M vectors; residual codes give
0.916 (f32 0.901 at ef 100). Without a graph PQ waits for one
(`VectorIndex::target`, saved in the index's config). **PQ and binary are
withdrawn**: `create_vector_index` and `quantize_vector_index` refuse them
(`refuse_withdrawn_quantization`). Binary (`Sq8::bits == 1`, card #999)
kept 0.54 at 1M even on residuals; PQ (card #1007) held 8.10 GiB at 1M x
768 against 8.38 for scalar and 10.95 for f32 (the documents keep their
own copy of each vector) at a third of scalar's speed. Their code stays,
reachable only from `VectorIndex::quantize_as`, for a later version.
Quantizing copies only the training sample (`Graph::live_sample_by_key`)
and computes residuals in place: copies of every vector ran a 1M x 768
index out of memory. `dequantize` decodes the codes back into an arena, with their error:
recreate the index for exact vectors. Saved as `FORMAT_V6` (V5 plus the
codes, bounds and coarse centroids); V5 is still read.

## Multivector Search (MaxSim)

A **multivector** index (card #1005, `VectorIndexConfig::multivector`)
reads a field holding a list of vectors; vector `i` of document `k` is the
graph node `k\u{1f}i` (`node_key`, `doc_of_node` takes the last
separator). A document's nodes are numbered from 0 with no gap and
replaced whole on every write (`remove_doc_nodes` counts until one is
missing). `vector_search` sends a multivector index to
`multivector_search`: the query is the query vectors end to end, each
fetches `MULTIVECTOR_CANDIDATES` x k nodes, and the documents they belong
to are scored by exact MaxSim from the documents' vectors. A filtered
search skips `filtered_walk` (nodes are not documents) and filters the
documents. `VectorIndexConfig` is bincode-encoded inside the index, so the
formats before V6 decode `LegacyVectorIndexConfig` (the 2.15 fields): a
field added to the config goes in V6 only.

## Filtered Graph Walks

A filtered search (`VECTOR_SEARCH(…, {filter})`, the driver's) follows the
filter in the walk at level 0 (`Graph::search_filtered`, called through
`Collection::filtered_walk`): every node is walked through, only one that
passes is kept, and `ef` bounds those kept. A node is checked on the
fields the filter names, read once and kept between queries in a map of
`storage/kept.rs` of its own (`kept::vertices` under a marker field), which
every single write forgets and every batch empties, as for traversals. A
write path that reaches neither `emit_change` nor
`invalidate_cached_queries` would leave filtered searches reading the old
values. An index below its graph threshold widens a plain search instead.

## Building while writes run

`collection/vector_builds.rs` fills a new index apart, then swaps it in: a
created index answers `Unavailable` (503) until then, a rebuilt one answers
from its old contents. Every write notes its key in the keyspace's state
(`KsState::note_vector_write`) **before** it looks the index up; the build
reads those documents again, the last ones with every key locked. A new write
path that changes documents must go through `update_vector_indexes_on_upsert`
/ `_on_delete`, after its commit, or a build loses it (card #1396).
