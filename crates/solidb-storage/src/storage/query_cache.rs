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

/// Configuration for query caching
/// Largest result set worth caching, in rows. The cache evicts by entry
/// count and TTL, never by bytes, so without this one client varying the
/// query text could park a thousand multi-hundred-megabyte result sets.
pub const MAX_CACHED_ROWS: usize = 10_000;

#[derive(Debug, Clone)]
pub struct QueryCacheConfig {
    /// Maximum number of queries to cache
    pub max_entries: usize,
    /// Time-to-live for cached query results
    pub ttl_secs: u64,
}

impl Default for QueryCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 1_000,
            ttl_secs: 60, // 1 minute default TTL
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
}

/// Entry map + per-collection invalidation index, guarded by a single lock.
#[derive(Default)]
struct Inner {
    entries: HashMap<String, CachedQueryResult>,
    /// collection_name -> set of cache keys referencing that collection
    by_collection: HashMap<String, HashSet<String>>,
}

impl Inner {
    /// Remove an entry and prune it from its collections' index sets,
    /// dropping index sets that become empty.
    fn remove_entry(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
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
    }
}

/// Query cache with TTL support and per-collection invalidation index.
pub struct QueryCache {
    inner: RwLock<Inner>,
    max_entries: usize,
    ttl: Duration,
}

impl QueryCache {
    pub fn new(max_entries: usize, ttl_secs: u64) -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            max_entries,
            ttl: Duration::from_secs(ttl_secs),
        }
    }

    pub fn with_config(config: &QueryCacheConfig) -> Self {
        Self::new(config.max_entries, config.ttl_secs)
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
        let collections = extract_collections_from_key(&query_hash);

        let mut inner = self.inner.write();

        // Checked under the write lock: an invalidation bumps the generation
        // before taking the lock, so either this sees the bump, or the
        // invalidation runs after this insert and removes it.
        if generation.is_some_and(|g| g != current_generation()) {
            return;
        }

        // Simple eviction: if over capacity, clear half the cache. Each
        // removal prunes only the index sets the entry belongs to.
        if inner.entries.len() >= self.max_entries {
            let keys_to_remove: Vec<String> = inner
                .entries
                .keys()
                .take(self.max_entries / 2)
                .cloned()
                .collect();
            for key in &keys_to_remove {
                inner.remove_entry(key);
            }
        }

        for coll in &collections {
            inner
                .by_collection
                .entry(coll.clone())
                .or_default()
                .insert(query_hash.clone());
        }
        inner.entries.insert(
            query_hash,
            CachedQueryResult {
                result,
                cached_at: Instant::now(),
                collections,
            },
        );
    }

    /// Invalidate all cached results.
    pub fn invalidate_all(&self) {
        bump_generation();
        let mut inner = self.inner.write();
        inner.entries.clear();
        inner.by_collection.clear();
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
        QueryCacheStats {
            entries: self.inner.read().entries.len(),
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
        Self::new(1_000, 60)
    }
}

#[derive(Debug, Clone)]
pub struct QueryCacheStats {
    pub entries: usize,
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

/// Hit, miss and entry counts for `/metrics`. Does not create the cache:
/// a scrape of a process that has never cached a query reports zeros.
pub fn metrics_snapshot() -> (u64, u64, usize) {
    let mut hits = 0u64;
    let mut misses = 0u64;
    LOOKUP_REGISTRY.for_each(|counts| {
        hits += counts.hits.load(Ordering::Relaxed);
        misses += counts.misses.load(Ordering::Relaxed);
    });
    let entries = QUERY_CACHE
        .get()
        .map(|cache| cache.inner.read().entries.len())
        .unwrap_or(0);
    (hits, misses, entries)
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
