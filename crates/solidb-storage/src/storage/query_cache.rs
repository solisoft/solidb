//! Query result cache for caching frequently executed query results.
//!
//! This module provides caching for query results to improve read performance.
//!
//! Concurrency model:
//! - One `parking_lot::RwLock` guards both the entry map and the
//!   per-collection invalidation index, so they can never diverge (a put
//!   racing an invalidate is fully serialized) and reads stay cheap and
//!   non-async on the request hot path (no `.await` suspension).
//! - Each entry remembers the collections it references, so eviction and
//!   invalidation only touch the index sets they belong to — O(matching
//!   entries), not O(total cache).

use crate::observability::per_thread::{PerThread, Registration, Slot};
use crate::storage::Instant;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Largest result set worth caching, in rows. Its bytes are bounded apart
/// (see [`QueryCache::worth_keeping`]): 1,000 rows with an embedding each
/// weigh 28 MB.
pub const MAX_CACHED_ROWS: usize = 10_000;

/// What the cached results may weigh together when `SOLIDB_QUERY_CACHE_MB`
/// does not say.
pub const DEFAULT_MAX_BYTES: usize = 128 << 20;

/// One result may take this fraction of the cache's bytes, so that a few
/// large ones do not push out all the others.
const LARGEST_SHARE: usize = 8;

/// `SOLIDB_QUERY_CACHE_MB` (`0`: nothing is cached).
fn configured_max_bytes() -> usize {
    std::env::var("SOLIDB_QUERY_CACHE_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(DEFAULT_MAX_BYTES, |mb| mb.saturating_mul(1 << 20))
}

/// About what `value` holds on the heap, itself excluded.
fn heap_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    const SLOT: usize = std::mem::size_of::<Value>();
    // A `BTreeMap` allocates nodes of 11 entries, about two thirds full, and
    // a whole one for a single field.
    const NODE: usize = 11 * (SLOT + std::mem::size_of::<String>()) + 16;
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.capacity(),
        Value::Array(items) => {
            items.capacity() * SLOT + items.iter().map(heap_bytes).sum::<usize>()
        }
        Value::Object(fields) => {
            let nodes = if fields.len() <= 11 {
                usize::from(!fields.is_empty())
            } else {
                fields.len().div_ceil(7)
            };
            nodes * NODE
                + fields
                    .iter()
                    .map(|(name, v)| name.capacity() + heap_bytes(v))
                    .sum::<usize>()
        }
    }
}

/// About what `rows` take in memory, or `None` past `limit`, where counting
/// stops.
fn rows_bytes(rows: &[serde_json::Value], limit: usize) -> Option<usize> {
    let mut bytes = std::mem::size_of_val(rows);
    for row in rows {
        if bytes > limit {
            return None;
        }
        bytes += heap_bytes(row);
    }
    (bytes <= limit).then_some(bytes)
}

/// Configuration for query caching
#[derive(Debug, Clone)]
pub struct QueryCacheConfig {
    /// Maximum number of queries to cache
    pub max_entries: usize,
    /// Time-to-live for cached query results
    pub ttl_secs: u64,
    /// What the cached results may weigh together, in bytes (approximate)
    pub max_bytes: usize,
}

impl Default for QueryCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 1_000,
            ttl_secs: 60, // 1 minute default TTL
            max_bytes: configured_max_bytes(),
        }
    }
}

/// A cached query result with metadata
pub struct CachedQueryResult {
    pub result: Arc<Vec<serde_json::Value>>,
    pub cached_at: Instant,
    /// Collections this entry references (parsed from the cache key at
    /// `put` time) so removal can prune only the matching index sets.
    collections: Vec<String>,
    /// About what the entry takes in memory.
    bytes: usize,
}

/// Entry map + per-collection invalidation index, guarded by a single lock.
#[derive(Default)]
struct Inner {
    entries: HashMap<String, CachedQueryResult>,
    /// collection_name -> set of cache keys referencing that collection
    by_collection: HashMap<String, HashSet<String>>,
    /// The sum of the entries' `bytes`.
    bytes: usize,
}

impl Inner {
    /// Remove an entry and prune it from its collections' index sets,
    /// dropping index sets that become empty. The rows are returned, for the
    /// caller to free once it has released the lock: freeing a large result
    /// takes milliseconds.
    fn remove_entry(&mut self, key: &str) -> Option<CachedQueryResult> {
        let removed = self.entries.remove(key);
        if let Some(entry) = &removed {
            self.bytes -= entry.bytes;
            for coll in &entry.collections {
                let emptied = match self.by_collection.get_mut(coll) {
                    Some(set) => {
                        set.remove(key);
                        set.is_empty()
                    }
                    None => false,
                };
                if emptied {
                    self.by_collection.remove(coll);
                }
            }
        }
        removed
    }

    /// Remove the entries past `ttl`.
    fn remove_expired(&mut self, ttl: Duration) -> Vec<CachedQueryResult> {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.cached_at.elapsed() >= ttl)
            .map(|(key, _)| key.clone())
            .collect();
        expired
            .iter()
            .filter_map(|key| self.remove_entry(key))
            .collect()
    }

    /// Remove the oldest entries until at most `entries` of them and `bytes`
    /// are left.
    fn shrink_to(&mut self, entries: usize, bytes: usize) -> Vec<CachedQueryResult> {
        let mut by_age: Vec<(Instant, String)> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.cached_at, key.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(cached_at, _)| *cached_at);
        let mut removed = Vec::new();
        for (_, key) in by_age {
            if self.entries.len() <= entries && self.bytes <= bytes {
                break;
            }
            removed.extend(self.remove_entry(&key));
        }
        removed
    }
}

/// Query cache with TTL support and per-collection invalidation index.
pub struct QueryCache {
    inner: RwLock<Inner>,
    max_entries: usize,
    max_bytes: usize,
    ttl: Duration,
}

impl QueryCache {
    pub fn new(max_entries: usize, ttl_secs: u64) -> Self {
        Self::with_config(&QueryCacheConfig {
            max_entries,
            ttl_secs,
            max_bytes: DEFAULT_MAX_BYTES,
        })
    }

    pub fn with_config(config: &QueryCacheConfig) -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            max_entries: config.max_entries,
            max_bytes: config.max_bytes,
            ttl: Duration::from_secs(config.ttl_secs),
        }
    }

    /// Whether `rows` are few and light enough to be cached. To ask before
    /// copying them for a `put`, which refuses them otherwise.
    pub fn worth_keeping(&self, rows: &[serde_json::Value]) -> bool {
        rows.len() <= MAX_CACHED_ROWS && self.weigh(rows).is_some()
    }

    fn weigh(&self, rows: &[serde_json::Value]) -> Option<usize> {
        if self.max_bytes == 0 {
            return None;
        }
        rows_bytes(rows, self.max_bytes / LARGEST_SHARE)
    }

    /// Free the entries past their TTL. [`Self::get`] does not serve them but
    /// leaves them in place, and an idle cache sees no `put`: the server
    /// calls this at intervals.
    pub fn remove_expired(&self) {
        let removed = self.inner.write().remove_expired(self.ttl);
        drop(removed);
    }

    /// Get a cached query result. Synchronous and non-blocking; safe to call
    /// from request hot paths.
    ///
    /// Every call counts as a hit or a miss, including an expired entry.
    /// Callers look up once. The tally is thread-local, so a lookup does not
    /// share a cache line with other cores or with this lock.
    pub fn get(&self, query_hash: &str) -> Option<Arc<Vec<serde_json::Value>>> {
        let found = {
            let inner = self.inner.read();
            match inner.entries.get(query_hash) {
                Some(cached) if cached.cached_at.elapsed() < self.ttl => {
                    Some(cached.result.clone())
                }
                _ => None,
            }
        };
        record_lookup(found.is_some());
        found
    }

    /// Store a query result in cache. Parses the cache key to maintain the
    /// per-collection invalidation index.
    pub fn put(&self, query_hash: String, result: Vec<serde_json::Value>) {
        self.put_checked(query_hash, Arc::new(result), None);
    }

    fn put_checked(
        &self,
        query_hash: String,
        result: Arc<Vec<serde_json::Value>>,
        generation: Option<u64>,
    ) {
        let Some(bytes) = self.weigh(&result) else {
            return;
        };
        let bytes = bytes + query_hash.len();
        let collections = extract_collections_from_key(&query_hash);

        // Declared before the lock, so freed after it.
        let mut removed = Vec::new();
        let mut inner = self.inner.write();

        // Checked under the write lock: an invalidation bumps the generation
        // before taking the lock, so either this sees the bump, or the
        // invalidation runs after this insert and removes it.
        if generation.is_some_and(|g| g != current_generation()) {
            return;
        }

        // The same query, run again after its entry expired.
        removed.extend(inner.remove_entry(&query_hash));
        // Over capacity: the expired entries go, then the oldest until half
        // is free, so that the next puts do not each look for room.
        let full = |inner: &Inner| {
            inner.entries.len() >= self.max_entries || inner.bytes + bytes > self.max_bytes
        };
        if full(&inner) {
            removed.extend(inner.remove_expired(self.ttl));
            if full(&inner) {
                removed.extend(inner.shrink_to(self.max_entries / 2, self.max_bytes / 2));
            }
        }

        for coll in &collections {
            inner
                .by_collection
                .entry(coll.clone())
                .or_default()
                .insert(query_hash.clone());
        }
        inner.bytes += bytes;
        inner.entries.insert(
            query_hash,
            CachedQueryResult {
                result,
                cached_at: Instant::now(),
                collections,
                bytes,
            },
        );
    }

    /// Invalidate all cached results.
    pub fn invalidate_all(&self) {
        bump_generation();
        let mut inner = self.inner.write();
        inner.entries.clear();
        inner.by_collection.clear();
        inner.bytes = 0;
    }

    /// Invalidate queries related to a specific collection. O(matches)
    /// instead of the previous O(total cache) scan.
    pub fn invalidate_collection(&self, collection_name: &str) {
        bump_generation();
        // Every document write lands here (twice for a driver update), and
        // most target a collection with nothing cached: check under the read
        // lock rather than serialising all writers on the write lock. The
        // generation bump above is what rejects a result computed before this
        // write, so an entry added after the check is not stale.
        if !self
            .inner
            .read()
            .by_collection
            .contains_key(collection_name)
        {
            return;
        }
        let mut inner = self.inner.write();
        let Some(keys_to_remove) = inner.by_collection.remove(collection_name) else {
            return;
        };
        for key in &keys_to_remove {
            // Also prunes cross-references from other collections' sets.
            inner.remove_entry(key);
        }
    }

    /// Invalidate every cached result computed against `db_name`, whatever
    /// collections it read. A database drop must not let a later database of
    /// the same name be answered with the dropped one's rows: keys carry only
    /// the database *name*, so without this a recreated database hits the old
    /// entries. O(total cache), which is fine for a rare DDL operation.
    pub fn invalidate_database(&self, db_name: &str) {
        bump_generation();
        // Keys are `"db/colls:hash"`; database names cannot contain ':' but
        // the trailing '/' keeps `foo` from matching `foobar`. A name that
        // itself contains '/' can only over-invalidate, which is safe.
        let prefix = format!("{}/", db_name);
        let mut inner = self.inner.write();
        let doomed: Vec<String> = inner
            .entries
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in &doomed {
            inner.remove_entry(key);
        }
    }

    /// Get cache statistics
    pub fn stats(&self) -> QueryCacheStats {
        let inner = self.inner.read();
        QueryCacheStats {
            entries: inner.entries.len(),
            bytes: inner.bytes,
            max_bytes: self.max_bytes,
            max_entries: self.max_entries,
            ttl_secs: self.ttl.as_secs(),
        }
    }

    /// Number of collections currently tracked by the invalidation index
    /// (test/observability helper).
    pub fn index_len(&self) -> usize {
        self.inner.read().by_collection.len()
    }
}

impl Default for QueryCache {
    fn default() -> Self {
        Self::with_config(&QueryCacheConfig::default())
    }
}

#[derive(Debug, Clone)]
pub struct QueryCacheStats {
    pub entries: usize,
    /// About what the entries take in memory.
    pub bytes: usize,
    pub max_bytes: usize,
    pub max_entries: usize,
    pub ttl_secs: u64,
}

/// Per-thread hit and miss tallies. A scrape sums them. Keeping the atomic
/// off `QueryCache` leaves the lock's cache line alone: an increment next to
/// the `RwLock` would bounce it between cores on every lookup.
pub struct LookupCounts {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
}

impl LookupCounts {
    const fn new() -> Self {
        Self {
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }
}

impl Slot for LookupCounts {
    fn retire_into(&self, retired: &Self) {
        for (from, into) in [(&self.hits, &retired.hits), (&self.misses, &retired.misses)] {
            into.fetch_add(from.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

static LOOKUP_REGISTRY: PerThread<LookupCounts> = PerThread::new(LookupCounts::new());

thread_local! {
    pub static LOOKUPS: Registration<LookupCounts> = LOOKUP_REGISTRY.register(LookupCounts::new());
}

#[inline]
fn record_lookup(hit: bool) {
    let _ = LOOKUPS.try_with(|counts| {
        let counter = if hit { &counts.hits } else { &counts.misses };
        counter.fetch_add(1, Ordering::Relaxed);
    });
}

/// Hit, miss and entry counts and the entries' bytes for `/metrics`. Does not create the cache:
/// a scrape of a process that has never cached a query reports zeros.
pub fn metrics_snapshot() -> (u64, u64, usize, usize) {
    let mut hits = 0u64;
    let mut misses = 0u64;
    LOOKUP_REGISTRY.for_each(|counts| {
        hits += counts.hits.load(Ordering::Relaxed);
        misses += counts.misses.load(Ordering::Relaxed);
    });
    let (entries, bytes) = QUERY_CACHE
        .get()
        .map(|cache| {
            let inner = cache.inner.read();
            (inner.entries.len(), inner.bytes)
        })
        .unwrap_or((0, 0));
    (hits, misses, entries, bytes)
}

/// Global query cache instance
static QUERY_CACHE: std::sync::OnceLock<QueryCache> = std::sync::OnceLock::new();

pub fn init_query_cache(config: &QueryCacheConfig) {
    let _ = QUERY_CACHE.set(QueryCache::with_config(config));
}

pub fn get_query_cache() -> &'static QueryCache {
    QUERY_CACHE.get_or_init(QueryCache::default)
}

/// Extract the collection names from a cache key built by `hash_query`.
/// Key format: `"db/coll1,coll2:hash"` (collections part may be empty).
pub fn extract_collections_from_key(key: &str) -> Vec<String> {
    let Some(slash_pos) = key.find('/') else {
        return vec![];
    };
    let after_slash = &key[slash_pos + 1..];
    let Some(colon_pos) = after_slash.rfind(':') else {
        return vec![];
    };
    let colls_str = &after_slash[..colon_pos];
    if colls_str.is_empty() {
        return vec![];
    }
    colls_str.split(',').map(|s| s.to_string()).collect()
}

/// Generation counter bumped by every invalidation. A reader snapshots it
/// before executing and stores its result only if it is unchanged, so a write
/// that lands while the query runs cannot be papered over by a `put` of the
/// pre-write rows after the invalidation already happened (audit P2).
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn bump_generation() {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Snapshot of the invalidation generation, for [`QueryCache::put_if_current`].
pub fn current_generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

impl QueryCache {
    /// Store `result` only if no invalidation happened since `generation`
    /// was taken (see [`current_generation`]).
    pub fn put_if_current(
        &self,
        query_hash: String,
        result: Vec<serde_json::Value>,
        generation: u64,
    ) {
        self.put_checked(query_hash, Arc::new(result), Some(generation));
    }

    /// [`Self::put_if_current`] for rows the caller goes on reading: the
    /// cache keeps them without a copy.
    pub fn put_shared_if_current(
        &self,
        query_hash: String,
        result: Arc<Vec<serde_json::Value>>,
        generation: u64,
    ) {
        self.put_checked(query_hash, result, Some(generation));
    }
}

/// Normalise a collection name for the invalidation index: storage-level
/// callers hold the qualified `db:coll` column-family name, handlers the short
/// one. The index is keyed on the short name (it over-invalidates the same
/// name in other databases, which is safe).
pub fn index_name(collection: &str) -> &str {
    let name = collection.rsplit(':').next().unwrap_or(collection);
    name.trim_matches('`')
}

/// Drop every cached result that read `collection` in `db_name`.
///
/// The entry point for write paths outside the HTTP handlers — replication
/// apply, queue workers, TTL expiry, `/sql` — which must call it after they
/// change documents, or `/cursor` keeps serving the pre-write rows until the
/// TTL runs out. `collection` may be short (`users`) or qualified
/// (`mydb:users`).
pub fn invalidate_collection(db_name: &str, collection: &str) {
    // The index is not partitioned by database; see `index_name`.
    let _ = db_name;
    get_query_cache().invalidate_collection(index_name(collection));
}

/// Drop every cached result computed against `db_name`. Called by
/// [`crate::storage::StorageEngine::delete_database`], so every path that
/// drops a database (HTTP, driver protocol, replication apply) is covered.
pub fn invalidate_database(db_name: &str) {
    get_query_cache().invalidate_database(db_name);
}

/// Drop the whole result cache (e.g. a transaction commit whose write set is
/// not tracked by name).
pub fn invalidate_all() {
    get_query_cache().invalidate_all();
}

/// The cache's bounds (card #1189): however many distinct queries come, it
/// holds at most `max_entries` results and an index entry per collection it
/// still holds a result for; an entry past its TTL is not served; an
/// invalidation leaves nothing of the collection, in the entries or the
/// index.
#[cfg(test)]
mod bounds_tests {
    use super::*;
    use serde_json::json;

    fn key(db: &str, colls: &str, n: usize) -> String {
        format!("{db}/{colls}:{n:016x}")
    }

    #[test]
    fn distinct_queries_never_grow_it_past_its_bound() {
        let cache = QueryCache::new(64, 60);
        for n in 0..10_000 {
            let coll = format!("c{}", n % 300);
            cache.put(key("db", &coll, n), vec![json!(n)]);
            let stats = cache.stats();
            assert!(stats.entries <= 64, "{} entries at {n}", stats.entries);
            assert!(
                cache.index_len() <= 64,
                "{} index sets at {n}",
                cache.index_len()
            );
        }
    }

    #[test]
    fn an_entry_past_its_ttl_is_not_served() {
        let cache = QueryCache::new(16, 0);
        cache.put(key("db", "c", 1), vec![json!(1)]);
        std::thread::sleep(Duration::from_millis(5));
        assert!(cache.get(&key("db", "c", 1)).is_none());
    }

    /// A row with an embedding: 768 numbers.
    fn heavy(n: usize) -> serde_json::Value {
        json!({"n": n, "embedding": vec![0.5; 768]})
    }

    fn of_bytes(max_bytes: usize) -> QueryCache {
        QueryCache::with_config(&QueryCacheConfig {
            max_entries: 1_000,
            ttl_secs: 60,
            max_bytes,
        })
    }

    #[test]
    fn large_results_never_grow_it_past_its_bytes() {
        let cache = of_bytes(4 << 20);
        for n in 0..500 {
            let rows: Vec<_> = (0..10).map(heavy).collect();
            assert!(cache.worth_keeping(&rows));
            cache.put(key("db", "c", n), rows);
            let stats = cache.stats();
            assert!(stats.bytes <= 4 << 20, "{} bytes at {n}", stats.bytes);
            assert!(
                cache.get(&key("db", "c", n)).is_some(),
                "the newest entry was evicted at {n}"
            );
        }
        assert!(cache.stats().entries >= 5, "{:?}", cache.stats());
        cache.invalidate_collection("c");
        assert_eq!(cache.stats().bytes, 0);
    }

    #[test]
    fn a_result_too_heavy_for_the_cache_is_not_kept() {
        let cache = of_bytes(4 << 20);
        cache.put(key("db", "c", 1), vec![json!(1)]);
        let rows: Vec<_> = (0..100).map(heavy).collect();
        assert!(!cache.worth_keeping(&rows));
        cache.put(key("db", "c", 2), rows);
        assert!(cache.get(&key("db", "c", 2)).is_none());
        assert!(cache.get(&key("db", "c", 1)).is_some());
        let off = of_bytes(0);
        off.put(key("db", "c", 1), vec![]);
        assert_eq!(off.stats().entries, 0);
    }

    #[test]
    fn expired_entries_are_freed_without_a_put() {
        let cache = QueryCache::new(16, 0);
        cache.put(key("db", "c", 1), vec![heavy(1)]);
        assert!(cache.stats().bytes > 768 * 32);
        cache.remove_expired();
        let stats = cache.stats();
        assert_eq!((stats.entries, stats.bytes), (0, 0));
        assert_eq!(cache.index_len(), 0);
    }

    #[test]
    fn the_same_query_cached_twice_counts_once() {
        let cache = QueryCache::new(16, 60);
        cache.put(key("db", "c", 1), vec![heavy(1)]);
        let once = cache.stats().bytes;
        cache.put(key("db", "c", 1), vec![heavy(1)]);
        assert_eq!(cache.stats().bytes, once);
        assert_eq!(cache.stats().entries, 1);
    }

    #[test]
    fn an_invalidation_leaves_nothing_of_its_collection() {
        let cache = QueryCache::new(1_000, 60);
        for n in 0..200 {
            cache.put(
                key("db", if n % 2 == 0 { "a" } else { "a,b" }, n),
                vec![json!(n)],
            );
        }
        cache.invalidate_collection("a");
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.index_len(), 0, "an index set outlived its entries");
        cache.put(key("db", "b", 1), vec![json!(1)]);
        cache.put(key("other", "b", 2), vec![json!(2)]);
        cache.invalidate_database("db");
        assert!(cache.get(&key("db", "b", 1)).is_none());
        assert!(cache.get(&key("other", "b", 2)).is_some());
    }
}
