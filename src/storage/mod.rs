/// The storage engine handle used throughout the codebase. The name predates
/// [`kv::Kv`]; it no longer means RocksDB is underneath.
pub type RocksDb = kv::Kv;

#[cfg(feature = "export-arrow")]
pub mod arrow_export;
#[cfg(feature = "export-arrow")]
pub mod arrow_import;
pub mod blocks;
pub mod cf_ops;
pub mod codec;
pub mod collection;
pub mod collection_registry;
pub mod columnar;
pub(crate) mod columnar_blocks;
pub mod constraint_check;
pub mod counters;
pub mod database;
pub mod document;
pub mod engine;
pub mod field_rules;
pub mod foreign_keys;
pub mod geo;
pub(crate) mod group_commit;
pub mod hnsw;
pub mod http_client;
pub mod index;
pub(crate) mod kept;
pub mod keyspace;
pub mod keyspace_gc;
pub mod keyspace_migration;
pub use solidb_kv as kv;
pub mod llm_client;
pub use solidb_kv::memory_limit;
pub mod pending_drops;
pub mod protected;
pub mod query_cache;
pub mod raw_rows;
pub(crate) mod raw_write;
pub mod schema;
pub mod semantic_query_cache;
pub mod serializer;
pub mod vector;

pub use collection::{
    Collection, CollectionStats, DiskUsage, FusionMethod, Guarded, HybridSearchOptions,
    HybridSearchResult,
};
pub use columnar::{
    AggregateOp, ColumnDef, ColumnFilter, ColumnType, ColumnarCollection, ColumnarCollectionMeta,
    ColumnarStats, CompressionType,
};
pub use database::Database;
pub use document::Document;
pub use engine::StorageEngine;
pub use geo::{distance_meters, GeoIndex, GeoIndexStats, GeoPoint};
pub use index::{
    bm25_score, calculate_idf, deserialize_fields, extract_field_value, fold_accents,
    generate_ngrams, levenshtein_distance, levenshtein_distance_bounded, ngram_similarity,
    normalize_text, tokenize, tokenize_folded, tokenize_spans, FulltextMatch, Index, IndexKind,
    IndexRef, IndexSpec, IndexStats, IndexType, TokenSpan, TtlIndex, TtlIndexStats,
    VectorIndexConfig, VectorIndexStats, VectorMetric, VectorQuantization, BM25_B, BM25_K1,
    LEVENSHTEIN_MAX_CHARS, NGRAM_SIZE,
};
pub use protected::{
    admin_write_collection_error, check_write_access, is_admin_write_collection,
    is_protected_collection, is_write_denied_collection, is_write_protected_collection,
    protected_collection_error, write_denied_collection_error, write_protected_collection_error,
    WriteActor, ADMIN_WRITE_COLLECTIONS, PROTECTED_COLLECTIONS, WRITE_PROTECTED_COLLECTIONS,
};
pub use schema::{
    CollectionSchema, SchemaCompilationError, SchemaValidationError, SchemaValidationMode,
    SchemaValidator, ValidationResult, ValidationViolation,
};
pub use vector::{VectorIndex, VectorSearchResult};
