#[allow(unused_imports)]
pub use crate::storage::keyspace::{Keyspace, KsBatchExt, KsCf, KsDbExt};
use crate::storage::kv::Kv as DB;
use dashmap::DashMap;
use parking_lot::RwLock;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

pub use super::document::Document;
pub use super::geo::{GeoIndex, GeoIndexStats};
pub use super::index::{
    FulltextMatch, Index, IndexStats, IndexType, TtlIndex, TtlIndexStats, VectorIndexConfig,
    VectorIndexStats, VectorQuantization,
};
pub use super::schema::SchemaValidator;
pub use super::vector::{VectorIndex, VectorSearchResult};
use cuckoofilter::CuckooFilter;
use fastbloom::BloomFilter;

pub mod auto_index;
pub mod blobs;
pub mod caps;
pub mod core;
pub mod counters;
pub mod crud;
pub mod fulltext;
pub mod geo;
pub mod hybrid;
pub(crate) mod index_builds;
pub mod index_check;
pub mod index_drops;
pub mod index_meta;
pub mod indexes;
pub mod locks;
pub mod raw_insert;
pub mod references;
pub mod replicated;
pub mod schema;
pub mod ttl;
pub mod txn;
mod value_counts;
pub mod vector;
mod vector_builds;
pub mod versioning;
pub use self::core::flush_dirty_vector_indexes;
pub use self::hybrid::{FusionMethod, HybridSearchOptions, HybridSearchResult};
pub use self::vector::QuantizationStats;

/// Key prefixes for different data types
pub use solidb_kv::DOC_PREFIX;
/// The name `explain` gives the documents read in `_key` order
/// (`Collection::primary_index`).
pub const PRIMARY_INDEX: &str = "primary key";
pub const IDX_PREFIX: &str = "idx:";
pub const IDX_META_PREFIX: &str = "idx_meta:";
pub const GEO_PREFIX: &str = "geo:";
pub const GEO_META_PREFIX: &str = "geo_meta:";
pub const FT_PREFIX: &str = "ft:"; // Fulltext n-gram entries
pub const FT_META_PREFIX: &str = "ft_meta:"; // Fulltext index metadata
pub const FT_TERM_PREFIX: &str = "ft_term:"; // Fulltext term → doc mapping
pub const STATS_COUNT_KEY: &str = "_stats:count"; // Document count
pub use solidb_kv::SHARD_CONFIG_KEY; // Sharding configuration
pub const SHARD_TABLE_KEY: &str = "_stats:shard_table"; // Sharding assignment table
pub const COLLECTION_TYPE_KEY: &str = "_stats:type"; // Collection type (document, edge)
pub const BLO_PREFIX: &str = "blo:"; // Blob chunk prefix
pub const BLO_TMP_PREFIX: &str = "blo_tmp:"; // Temp blob chunk prefix (resumable uploads)
pub const TTL_META_PREFIX: &str = "ttl_meta:"; // TTL index metadata
pub const TTL_EXPIRY_PREFIX: &str = "ttl_exp:"; // TTL expiry index: ttl_exp:<index>:<ts, 20 digits>:<doc_key>
/// Where expiry entries used to live: `doc:ttl_exp::<index>:<ts>:<doc_key>`
/// (note the doubled colon). Inside `doc:` they counted as documents and a
/// client-chosen `_key` could forge one (audit H8). Still read by the reaper,
/// which migrates them; never written.
pub const LEGACY_TTL_EXPIRY_PREFIX: &str = "doc:ttl_exp:";

pub const BLO_IDX_PREFIX: &str = "blo_idx:"; // Bloom filter index prefix
pub const CFO_IDX_PREFIX: &str = "cfo_idx:"; // Cuckoo filter index prefix
pub const SCHEMA_KEY: &str = "_stats:schema"; // JSON Schema for validation
pub const FIELD_RULES_KEY: &str = "_stats:field_rules"; // storage::field_rules
pub const VEC_META_PREFIX: &str = "vec_meta:"; // Vector index metadata
pub const VEC_DATA_PREFIX: &str = "vec_data:"; // Vector index data (serialized VectorIndex)
pub const VEC_CHUNK_PREFIX: &str = "vec_chunk:"; // Vector index data saved in pieces (`collection/vector.rs`, `persist_vector_index_map`)
pub const EMBED_PENDING_PREFIX: &str = "embed_pending:"; // Pending auto-embedding markers (index:doc_key -> empty)
pub const DOCV_PREFIX: &str = "docv:"; // Document version history (docv:<key>:<inverted_ts> -> VersionRecord)
pub const VERSIONING_META_KEY: &str = "versioning_enabled"; // Per-collection versioning flag
pub const AUTO_INDEX_META_KEY: &str = "auto_index_enabled"; // Query-driven auto-index opt-in
pub use solidb_kv::ROW_POLICY_META_KEY; // SDBQL predicate injected on FOR scans
pub const NGRAM_SIZE: usize = 3;

/// Type of change event
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeType {
    Insert,
    Update,
    Delete,
    /// Whole collection cleared. Emitted once by `truncate()` instead of one
    /// `Delete` per document, so subscribers aren't flooded on large wipes.
    Truncate,
}

/// Real-time change event
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChangeEvent {
    #[serde(rename = "type")]
    pub type_: ChangeType,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_data: Option<Value>,
}

/// Fulltext index metadata
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FulltextIndex {
    pub name: String,
    #[serde(
        alias = "field",
        deserialize_with = "crate::storage::index::deserialize_fields"
    )]
    pub fields: Vec<String>,
    #[serde(default = "default_min_length")]
    pub min_length: usize,
    /// Store and search terms with accents folded (`é` → `e`, `ß` → `ss`), so
    /// "helene" finds "Hélène". Opt-in: indexes stored before the option
    /// existed load as false and keep their unfolded terms.
    #[serde(default)]
    pub fold_accents: bool,
}

fn default_min_length() -> usize {
    3
}

/// What a write guarded by a revision did: see
/// [`Collection::update_if_unchanged`].
#[derive(Debug)]
pub enum Guarded {
    /// Written: the stored document as it now is.
    Written(Document),
    /// Not written: the document has moved on since the revision the caller
    /// read. Its current revision.
    Moved(String),
}

/// Collection statistics including disk usage
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CollectionStats {
    pub name: String,
    pub document_count: usize,
    pub chunk_count: usize,
    pub disk_usage: DiskUsage,
}

/// Disk usage statistics for a collection
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiskUsage {
    /// Total size of SST files in bytes
    pub sst_files_size: u64,
    /// Estimated live data size in bytes
    pub live_data_size: u64,
    /// Number of SST files
    pub num_sst_files: u64,
    /// Size of memtables in bytes
    pub memtable_size: u64,
}

/// Represents a collection of documents backed by RocksDB
pub struct Collection {
    /// Collection name, `db:coll` (for a legacy collection also its column
    /// family's name).
    pub name: String,
    /// RocksDB instance - thread-safe for reads and writes
    pub db: Arc<DB>,
    /// Where this collection's keys live (own column family, or a prefix in
    /// the shared one). Every read and write goes through it.
    pub ks: Keyspace,
    /// Cached document count (atomic for lock-free updates)
    pub doc_count: Arc<AtomicUsize>,
    /// Held by a recount, one at a time: how many times `doc_count` was set
    /// outright (a truncate, a refresh). A recount that finds it moved has
    /// nothing left to correct.
    pub(crate) recounts: Arc<(parking_lot::Mutex<()>, std::sync::atomic::AtomicU64)>,
    /// Cached blob chunk count (atomic for lock-free updates).
    ///
    /// Only meaningful once `chunk_count_ready` is set — see
    /// [`Collection::ensure_chunk_count`].
    pub chunk_count: Arc<AtomicUsize>,
    /// Whether `chunk_count` has been resolved from disk.
    ///
    /// Counting blob chunks means walking every `blo:` key, and
    /// `Collection::new` used to do it for every collection on every handle —
    /// including the ~96% that hold no blob at all. It is now deferred to the
    /// first read or write that actually needs the number.
    pub chunk_count_ready: Arc<AtomicBool>,
    /// Whether count needs to be persisted to disk
    pub count_dirty: Arc<AtomicBool>,
    /// Last flush time in seconds since UNIX epoch (for throttling)
    pub last_flush_time: Arc<std::sync::atomic::AtomicU64>,
    /// Whether in-memory vector indexes have changes not yet persisted to disk
    pub vec_dirty: Arc<AtomicBool>,
    /// Last vector-index persist time in seconds since UNIX epoch (throttling)
    pub vec_last_persist: Arc<std::sync::atomic::AtomicU64>,
    /// Broadcast channel for real-time change events
    pub change_sender: Arc<tokio::sync::broadcast::Sender<ChangeEvent>>,
    /// Collection type (document, edge, blob)
    pub collection_type: Arc<RwLock<String>>,
    /// In-memory Bloom filters for indexes (DashMap for lock-free concurrent access)
    pub bloom_filters: Arc<DashMap<String, BloomFilter>>,
    /// In-memory Cuckoo filters for indexes (DashMap for lock-free concurrent access)
    pub cuckoo_filters: Arc<DashMap<String, CuckooFilter<DefaultHasher>>>,
    /// In-memory vector indexes (DashMap for lock-free concurrent access)
    pub vector_indexes: Arc<DashMap<String, Arc<VectorIndex>>>,
    /// Cached compiled schema validator
    pub schema_validator: Arc<RwLock<Option<SchemaValidator>>>,
    /// Hash of cached schema for invalidation detection
    pub schema_hash: Arc<RwLock<Option<u64>>>,
    /// What this collection has to do with foreign keys, with the epoch it
    /// was read at (`storage::foreign_keys`).
    pub fk_links: Arc<RwLock<references::CachedLinks>>,
}

impl Clone for Collection {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            db: self.db.clone(),
            ks: self.ks.clone(),
            doc_count: self.doc_count.clone(),
            recounts: self.recounts.clone(),
            chunk_count: self.chunk_count.clone(),
            chunk_count_ready: self.chunk_count_ready.clone(),
            count_dirty: self.count_dirty.clone(),
            last_flush_time: self.last_flush_time.clone(),
            vec_dirty: self.vec_dirty.clone(),
            vec_last_persist: self.vec_last_persist.clone(),
            change_sender: self.change_sender.clone(),
            collection_type: self.collection_type.clone(),
            bloom_filters: self.bloom_filters.clone(),
            cuckoo_filters: self.cuckoo_filters.clone(),
            vector_indexes: self.vector_indexes.clone(),
            schema_validator: self.schema_validator.clone(),
            schema_hash: self.schema_hash.clone(),
            fk_links: self.fk_links.clone(),
        }
    }
}

impl std::fmt::Debug for Collection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collection")
            .field("name", &self.name)
            .finish()
    }
}

/// Subtract `n` from a counter, flooring at 0 instead of wrapping to
/// `usize::MAX`. A compare-exchange loop rather than `fetch_update`, which
/// Rust 1.99 deprecates in favour of `try_update` — a name the MSRV (1.91)
/// does not have.
pub fn saturating_sub_usize(counter: &AtomicUsize, n: usize) {
    let mut current = counter.load(std::sync::atomic::Ordering::Relaxed);
    while let Err(actual) = counter.compare_exchange_weak(
        current,
        current.saturating_sub(n),
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    ) {
        current = actual;
    }
}

/// [`saturating_sub_usize`] for a `u64` counter.
pub fn saturating_sub_u64(counter: &std::sync::atomic::AtomicU64, n: u64) {
    let mut current = counter.load(std::sync::atomic::Ordering::Relaxed);
    while let Err(actual) = counter.compare_exchange_weak(
        current,
        current.saturating_sub(n),
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    ) {
        current = actual;
    }
}
