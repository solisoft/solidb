use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::keyspace::KsId;
use crate::storage::kv::Kv as DB;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// Minimum seconds between throttled vector-index persists during bulk writes.
/// The trailing window is made durable by the shutdown flush
/// (`flush_vector_indexes` via the engine's flush-all).
const VEC_PERSIST_THROTTLE_SECS: u64 = 5;

/// Whether some store has begun shutting down (card #1084): the fast path
/// of [`Collection::count_changed`], false for the whole life of a server.
static CLOSING_ANY: AtomicBool = AtomicBool::new(false);
/// The stores (by `Arc<DB>` address) whose counts a shutdown is writing,
/// each with whether a count changed after that began.
static CLOSING: Lazy<parking_lot::Mutex<std::collections::HashMap<usize, bool>>> =
    Lazy::new(Default::default);

/// A shutdown of `db` begins: from now on a count that changes in it
/// clears the clean-shutdown marker, so that the next start recounts. A
/// second shutdown path that begins closing keeps what the first saw: it
/// used to forget it, and vouched for counts a late write had changed.
pub fn begin_closing(db: &Arc<DB>) {
    CLOSING
        .lock()
        .entry(Arc::as_ptr(db) as usize)
        .or_insert(false);
    CLOSING_ANY.store(true, Ordering::SeqCst);
}

/// `db` is closed: its address may be another store's next.
pub fn forget_closing(db: &Arc<DB>) {
    let mut closing = CLOSING.lock();
    closing.remove(&(Arc::as_ptr(db) as usize));
    if closing.is_empty() {
        CLOSING_ANY.store(false, Ordering::SeqCst);
    }
}

/// Run `vouch`, which writes the clean-shutdown marker, unless a count of
/// `db` changed since [`begin_closing`]; whether it ran. A change that comes
/// while it runs waits, then clears the marker it wrote: at no instant does
/// the marker stand over a changed count, whenever the process exits.
pub fn vouch_if_unchanged(db: &Arc<DB>, vouch: impl FnOnce()) -> bool {
    let closing = CLOSING.lock();
    let changed = closing
        .get(&(Arc::as_ptr(db) as usize))
        .copied()
        .unwrap_or(false);
    if !changed {
        vouch();
    }
    !changed
}

fn now_secs() -> u64 {
    crate::storage::SystemTime::now()
        .duration_since(crate::storage::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Claim the dirty flag and persist every in-memory vector index of one
/// collection. Shared by `Collection::flush_vector_indexes` and the periodic
/// dirty-set drain, which holds only weak handles and so has no `Collection`.
/// Returns false when the persist failed and the flag was re-armed.
fn flush_vector_index_map(
    db: &DB,
    ks: &Keyspace,
    name: &str,
    indexes: &DashMap<String, Arc<VectorIndex>>,
    dirty: &AtomicBool,
    last_persist: &AtomicU64,
) -> bool {
    // Claim the dirty flag up front so a writer that dirties again after we
    // snapshot the index isn't wrongly cleared (mirrors `flush_stats`).
    if !dirty.swap(false, Ordering::Relaxed) {
        return true; // Nothing to persist
    }
    if let Err(e) = Collection::persist_vector_index_map(db, ks, name, indexes) {
        tracing::warn!("Failed to persist vector indexes: {}", e);
        // Re-arm so a later throttled call / shutdown flush retries rather
        // than silently dropping the change.
        dirty.store(true, Ordering::Relaxed);
        return false;
    }
    last_persist.store(now_secs(), Ordering::Relaxed);
    true
}

/// A collection whose vector indexes changed since their last persist. Weak
/// handles only: the registry must never keep a dropped engine
/// instance open.
struct DirtyVecEntry {
    db: Weak<DB>,
    ks: Keyspace,
    name: String,
    vector_indexes: Weak<DashMap<String, Arc<VectorIndex>>>,
    vec_dirty: Arc<AtomicBool>,
    vec_last_persist: Arc<AtomicU64>,
}

/// Shard configuration per shared keyspace. Read by every query that scans
/// the collection (twice for a driver query: once to pick inline execution,
/// once by the scan), written only by [`Collection::set_shard_config`] —
/// which updates this — and kept by `truncate`. Keyed by the database *and*
/// the keyspace id: ids are never reused within one database, but every
/// database numbers from the start, so two engines in one process (tests,
/// tools) used to read each other's configs. An entry is served only while its
/// database is the same live instance, since a freed address can be reused.
/// Legacy (per-CF) collections are not cached: their id is a reusable name.
type ShardConfigEntry = (Weak<DB>, Option<solidb_types::CollectionShardConfig>);
static SHARD_CONFIGS: Lazy<DashMap<(usize, KsId), ShardConfigEntry>> = Lazy::new(DashMap::new);

static DIRTY_VECTOR_INDEXES: Lazy<DashMap<(usize, crate::storage::keyspace::KsId), DirtyVecEntry>> =
    Lazy::new(DashMap::new);

/// Persist every vector index whose changes are older than the throttle
/// window (audit D9). Single-document writes only mark an index dirty and
/// persist on a later write, so without this a quiet collection could hold
/// unpersisted vectors until shutdown. Calling it every
/// `VEC_PERSIST_THROTTLE_SECS` bounds that window to about twice the throttle.
/// Blocking (it serializes whole indexes): call it off the async runtime.
/// Returns the number of collections persisted.
pub fn flush_dirty_vector_indexes() -> usize {
    let now = now_secs();
    let due: Vec<(usize, crate::storage::keyspace::KsId)> = DIRTY_VECTOR_INDEXES
        .iter()
        .filter(|e| {
            now.saturating_sub(e.vec_last_persist.load(Ordering::Relaxed))
                >= VEC_PERSIST_THROTTLE_SECS
        })
        .map(|e| e.key().clone())
        .collect();

    let mut flushed = 0;
    for key in due {
        let Some((_, entry)) = DIRTY_VECTOR_INDEXES.remove(&key) else {
            continue;
        };
        let (Some(db), Some(indexes)) = (entry.db.upgrade(), entry.vector_indexes.upgrade()) else {
            continue; // engine or handle gone; nothing left to persist into
        };
        if entry.ks.handle(&db).is_none() {
            continue; // collection dropped
        }
        if flush_vector_index_map(
            &db,
            &entry.ks,
            &entry.name,
            &indexes,
            &entry.vec_dirty,
            &entry.vec_last_persist,
        ) {
            flushed += 1;
        } else {
            // Keep it registered so the next drain retries.
            DIRTY_VECTOR_INDEXES.insert(key, entry);
        }
    }
    flushed
}

impl Collection {
    /// A handle on a legacy collection: its own column family named `name`.
    pub fn new(name: String, db: Arc<DB>) -> Self {
        let ks = Keyspace::legacy(&db, &name);
        Self::open(name, ks, db)
    }

    /// A handle on the collection `name` whose keys live in `ks`.
    pub fn open(name: String, ks: Keyspace, db: Arc<DB>) -> Self {
        // Load cached count from disk, or calculate if not present
        let count = if let Some(cf) = ks.handle(&db) {
            match db.get_ks(&cf, STATS_COUNT_KEY.as_bytes()) {
                Ok(Some(bytes)) => String::from_utf8_lossy(&bytes)
                    .parse::<usize>()
                    .unwrap_or(0),
                // No cached count - calculate from documents
                _ => Self::count_doc_entries(&db, &cf),
            }
        } else {
            0
        };

        // The blob chunk count is resolved lazily: see `ensure_chunk_count`.
        // Doing it here cost a full `blo:` walk per collection handle, for
        // every collection in the instance, on every startup.
        let (change_sender, _) = tokio::sync::broadcast::channel(100);

        // Load collection type
        let collection_type = if let Some(cf) = ks.handle(&db) {
            match db.get_ks(&cf, COLLECTION_TYPE_KEY.as_bytes()) {
                Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).to_string(),
                _ => "document".to_string(),
            }
        } else {
            "document".to_string()
        };

        if Self::is_view_backing(&db, &name, &ks) {
            ks.state().view_backing.store(true, Ordering::Release);
        }
        let collection = Self {
            name,
            db,
            ks,
            doc_count: Arc::new(AtomicUsize::new(count)),
            recounts: Arc::default(),
            chunk_count: Arc::new(AtomicUsize::new(0)),
            chunk_count_ready: Arc::new(AtomicBool::new(false)),
            count_dirty: Arc::new(AtomicBool::new(false)),
            last_flush_time: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vec_dirty: Arc::new(AtomicBool::new(false)),
            vec_last_persist: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            change_sender: Arc::new(change_sender),
            collection_type: Arc::new(RwLock::new(collection_type)),
            bloom_filters: Arc::new(DashMap::new()),
            cuckoo_filters: Arc::new(DashMap::new()),
            vector_indexes: Arc::new(DashMap::new()),
            schema_validator: Arc::new(RwLock::new(None)),
            schema_hash: Arc::new(RwLock::new(None)),
            fk_links: Arc::default(),
        };
        collection.configure_counts();
        collection
    }

    /// Count live documents under `doc:`. Pre-H8 TTL expiry entries also live
    /// there (`doc:ttl_exp::…`) with an empty value; a serialized document is
    /// never empty, so skipping empty values excludes exactly those.
    pub fn count_doc_entries(db: &DB, cf: &KsCf) -> usize {
        Self::count_doc_entries_at(db, cf, None)
    }

    /// [`Self::count_doc_entries`] as `snapshot` sees them.
    pub(crate) fn count_doc_entries_at(
        db: &DB,
        cf: &KsCf,
        snapshot: Option<&crate::storage::kv::KvSnapshot<'_>>,
    ) -> usize {
        let prefix = DOC_PREFIX.as_bytes();
        let from =
            crate::storage::kv::IterMode::From(prefix, crate::storage::kv::Direction::Forward);
        db.iterator_ks_bounded_at(cf, from, None, None, snapshot)
            .take_while(|r| r.as_ref().is_ok_and(|(k, _)| k.starts_with(prefix)))
            .filter(|r| r.as_ref().is_ok_and(|(_, v)| !v.is_empty()))
            .count()
    }

    /// Resolve `chunk_count` from disk on first use.
    ///
    /// Walks the collection's `blo:` keys exactly once per handle lineage —
    /// the flag and the counter are both shared by every clone. Callers that
    /// read *or* adjust the count must go through this first, otherwise an
    /// increment applied before the walk would be counted twice: the walk
    /// stores an absolute value read from disk, which already includes it.
    pub fn ensure_chunk_count(&self) {
        if self.chunk_count_ready.load(Ordering::Acquire) {
            return;
        }
        let count = match self.ks.handle(&self.db) {
            Some(cf) => {
                let prefix = BLO_PREFIX.as_bytes();
                self.db
                    .prefix_iterator_ks(&cf, prefix)
                    .take_while(|r| r.as_ref().is_ok_and(|(k, _)| k.starts_with(prefix)))
                    .count()
            }
            None => 0,
        };
        // Whoever wins publishes its walk; a loser's walk saw the same disk
        // state, so either answer is correct.
        if self
            .chunk_count_ready
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.chunk_count.store(count, Ordering::Relaxed);
        }
    }

    /// An immutable identity across renames and cache eviction.
    pub fn backing_id(&self) -> DbResult<u64> {
        match self.ks.id() {
            KsId::Shared(id) => Ok(*id),
            KsId::Legacy(_) => Err(DbError::OperationNotSupported(
                "Materialized views require shared keyspaces".into(),
            )),
        }
    }

    pub(crate) fn is_view_backing(db: &Arc<DB>, name: &str, ks: &Keyspace) -> bool {
        let view_backing = ks
            .handle(db)
            .is_some_and(|cf| db.get_ks(&cf, b"_sys:view").ok().flatten().is_some());
        // Before the marker was persisted, only the catalog recorded ownership.
        // Match the keyspace id so a namesake never inherits a stale definition.
        let catalog_owner = || -> Option<bool> {
            let KsId::Shared(id) = ks.id() else {
                return None;
            };
            let (database, short) = name.split_once(':')?;
            let views = crate::storage::collection_registry::keyspace_of(
                db,
                &format!("{database}:_views"),
                |_| false,
            )?;
            let bytes = db.get_ks(&views.handle(db)?, Self::doc_key(short)).ok()??;
            let row = crate::storage::serializer::deserialize_doc_as_value(&bytes).ok()?;
            Some(row["type"] == "materialized" && row["backing_id"].as_u64() == Some(*id))
        };
        view_backing || catalog_owner() == Some(true)
    }

    pub fn ensure_writable_rows(&self) -> DbResult<()> {
        if self.ks.state().view_backing.load(Ordering::Acquire) {
            return Err(DbError::ConflictError(
                "Materialized view rows are managed by REFRESH".into(),
            ));
        }
        Ok(())
    }

    pub fn get_type(&self) -> String {
        self.collection_type.read().clone()
    }

    /// Set collection type (persists to disk)
    pub fn set_type(&self, type_: &str) -> DbResult<()> {
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        self.db
            .put_ks(&cf, COLLECTION_TYPE_KEY.as_bytes(), type_.as_bytes())
            .map_err(|e| DbError::InternalError(format!("Failed to set collection type: {}", e)))?;

        // Update in-memory state
        *self.collection_type.write() = type_.to_string();

        Ok(())
    }

    /// A count changed: flush it later. During a shutdown, after the counts
    /// were written (card #1084), the clean-shutdown marker no longer holds:
    /// a write the server was still applying (a replicated batch, a request
    /// in flight) would be missing from the count the next start trusts.
    #[inline]
    pub(crate) fn count_changed(&self) {
        self.count_dirty.store(true, Ordering::Relaxed);
        if CLOSING_ANY.load(Ordering::SeqCst) {
            self.count_changed_while_closing();
        }
    }

    #[cold]
    fn count_changed_while_closing(&self) {
        let key = Arc::as_ptr(&self.db) as usize;
        {
            let mut closing = CLOSING.lock();
            match closing.get_mut(&key) {
                Some(late) => *late = true,
                None => return,
            }
        }
        if let Some(meta) = self.db.cf_handle(crate::storage::engine::META_CF) {
            let _ = self
                .db
                .delete_cf(&meta, crate::storage::engine::CLEAN_SHUTDOWN_KEY.as_bytes());
        }
    }

    /// Flush count to disk if dirty (call periodically or on shutdown)
    pub fn flush_stats(&self) {
        if self.count_dirty.swap(false, Ordering::Relaxed) {
            let count = self.doc_count.load(Ordering::Relaxed);
            if let Some(cf) = self.ks.handle(&self.db) {
                let _ = self.db.put_ks(
                    &cf,
                    STATS_COUNT_KEY.as_bytes(),
                    count.to_string().as_bytes(),
                );
            }
            // Update last flush time
            let now = now_secs();
            self.last_flush_time.store(now, Ordering::Relaxed);
        }
    }

    /// Flush count to disk if dirty AND at least 1 second has passed since last flush
    /// Use this during bulk operations to avoid excessive disk writes
    pub fn flush_stats_throttled(&self) {
        if !self.count_dirty.load(Ordering::Relaxed) {
            return; // Nothing to flush
        }

        let now = now_secs();
        let last = self.last_flush_time.load(Ordering::Relaxed);

        // Only flush if at least 1 second has passed
        if now > last {
            self.flush_stats();
        }
    }

    /// Persist vector indexes to disk, but at most once per
    /// `VEC_PERSIST_THROTTLE_SECS` and only when there are unpersisted changes.
    ///
    /// `persist_vector_indexes()` re-serializes the *entire* index (all vectors +
    /// the HNSW graph) into a single blob, so calling it after every write batch
    /// during a bulk load is O(batches × index size) — the dominant cost when a
    /// large embedding-bearing collection is (re)loaded. Throttling collapses that
    /// burst to roughly one persist per window. The trailing window is made
    /// durable by `flush_vector_indexes()` on shutdown — the same
    /// throttle-on-write + flush-on-shutdown model already used for collection
    /// stats (`flush_stats` / `flush_stats_throttled`). A hard crash can lose at
    /// most the last window of index updates, which are recoverable by rebuilding
    /// the index from the documents' embedding fields.
    pub fn persist_vector_indexes_throttled(&self) {
        if !self.vec_dirty.load(Ordering::Relaxed) {
            return; // Nothing to persist
        }
        let now = now_secs();
        // Persist at most once per VEC_PERSIST_THROTTLE_SECS. This interval is
        // deliberately larger than one second: a single write batch against a
        // big index can itself take >1s (full-index re-serialize), so a 1s
        // window would still persist on every batch and defeat the throttle.
        if now.saturating_sub(self.vec_last_persist.load(Ordering::Relaxed))
            < VEC_PERSIST_THROTTLE_SECS
        {
            return;
        }
        self.flush_vector_indexes();
    }

    /// Persist vector indexes to disk if there are unpersisted changes,
    /// regardless of throttle. Called on shutdown (via the engine's flush-all)
    /// so the trailing throttle window can't be lost across a graceful restart.
    pub fn flush_vector_indexes(&self) {
        let _ = flush_vector_index_map(
            &self.db,
            &self.ks,
            &self.name,
            &self.vector_indexes,
            &self.vec_dirty,
            &self.vec_last_persist,
        );
    }

    /// Record that an in-memory vector index changed. The first change after
    /// a persist also registers the collection with the process-wide dirty
    /// set drained by [`flush_dirty_vector_indexes`] (audit D9), so a change
    /// with no later write behind it is still persisted within a bounded time
    /// once something calls that periodically.
    pub fn mark_vec_dirty(&self) {
        if self.vec_dirty.swap(true, Ordering::Relaxed) {
            return; // already registered
        }
        DIRTY_VECTOR_INDEXES.insert(
            (Arc::as_ptr(&self.db) as usize, self.ks.id().clone()),
            DirtyVecEntry {
                db: Arc::downgrade(&self.db),
                ks: self.ks.clone(),
                name: self.name.clone(),
                vector_indexes: Arc::downgrade(&self.vector_indexes),
                vec_dirty: self.vec_dirty.clone(),
                vec_last_persist: self.vec_last_persist.clone(),
            },
        );
    }

    /// Compact the collection to remove tombstones and reclaim space
    pub fn compact(&self) {
        if let Some(cf) = self.ks.handle(&self.db) {
            self.db.compact_range_ks(&cf, None::<&[u8]>, None::<&[u8]>);
        }
    }

    /// Get usage statistics
    pub fn stats(&self) -> CollectionStats {
        let disk_usage = self.disk_usage();

        CollectionStats {
            name: self.name.clone(),
            document_count: self.doc_count.load(Ordering::Relaxed),
            chunk_count: {
                self.ensure_chunk_count();
                self.chunk_count.load(Ordering::Relaxed)
            },
            disk_usage,
        }
    }

    /// Get disk usage statistics for this collection
    pub fn disk_usage(&self) -> DiskUsage {
        let cf = match self.ks.handle(&self.db) {
            Some(cf) => cf,
            None => {
                return DiskUsage {
                    sst_files_size: 0,
                    live_data_size: 0,
                    num_sst_files: 0,
                    memtable_size: 0,
                }
            }
        };

        // A shared keyspace is a slice of one column family whose properties
        // describe every collection at once: size the key range instead.
        // Approximate, and flushed data only — the memtable and the SST file
        // count cannot be attributed to one keyspace.
        if !self.ks.is_legacy() {
            let size = self.ks.approximate_size(&self.db);
            return DiskUsage {
                sst_files_size: size,
                live_data_size: size,
                num_sst_files: 0,
                memtable_size: 0,
            };
        }
        // Legacy: the collection is the whole column family. solistore
        // keeps no per-family figures: size its whole key range.
        let size = self.db.approximate_size_cf(&cf.cf, b"", &[0xFF; 32]);
        let (sst_files_size, live_data_size, num_sst_files, memtable_size) = (size, size, 0, 0);

        DiskUsage {
            sst_files_size,
            live_data_size,
            num_sst_files,
            memtable_size,
        }
    }

    // ==================== Sharding Configuration ====================

    /// Set sharding configuration for this collection
    pub fn set_shard_config(&self, config: &solidb_types::CollectionShardConfig) -> DbResult<()> {
        // A foreign key is checked against this node's documents only.
        if config.num_shards > 0 && self.fk().is_some() {
            return Err(DbError::OperationNotSupported(format!(
                "'{}' takes part in a foreign key and cannot be sharded",
                self.name
            )));
        }
        // A counter is one sequence: each shard would count its own.
        if config.num_shards > 0 && !self.counter_defs().is_empty() {
            return Err(DbError::OperationNotSupported(format!(
                "'{}' has a counter and cannot be sharded",
                self.name
            )));
        }
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        let config_bytes = serde_json::to_vec(config)?;
        self.db
            .put_ks(&cf, SHARD_CONFIG_KEY.as_bytes(), &config_bytes)
            .map_err(|e| DbError::InternalError(format!("Failed to store shard config: {}", e)))?;
        if matches!(self.ks.id(), KsId::Shared(_)) {
            SHARD_CONFIGS.insert(
                self.shard_config_key(),
                (Arc::downgrade(&self.db), Some(config.clone())),
            );
        }

        tracing::info!(
            "[SHARD_CONFIG] Saved config for {}: {:?}",
            self.name,
            config
        );

        Ok(())
    }

    /// Get sharding configuration for this collection (None if not sharded)
    pub fn get_shard_config(&self) -> Option<solidb_types::CollectionShardConfig> {
        let cached = matches!(self.ks.id(), KsId::Shared(_));
        if cached {
            if let Some(entry) = SHARD_CONFIGS.get(&self.shard_config_key()) {
                let (db, config) = entry.value();
                if db.upgrade().is_some_and(|db| Arc::ptr_eq(&db, &self.db)) {
                    return config.clone();
                }
            }
        }
        let cf = self.ks.handle(&self.db)?;
        let config: Option<solidb_types::CollectionShardConfig> = self
            .db
            .get_ks(&cf, SHARD_CONFIG_KEY.as_bytes())
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if cached {
            SHARD_CONFIGS.insert(
                self.shard_config_key(),
                (Arc::downgrade(&self.db), config.clone()),
            );
        }
        config
    }

    fn shard_config_key(&self) -> (usize, KsId) {
        (Arc::as_ptr(&self.db) as usize, self.ks.id().clone())
    }

    /// Save shard table to storage (persisting assignments)
    pub fn set_shard_table(&self, table: &solidb_types::ShardTable) -> DbResult<()> {
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        let table_bytes = serde_json::to_vec(table)?;
        self.db
            .put_ks(&cf, SHARD_TABLE_KEY.as_bytes(), &table_bytes)
            .map_err(|e| DbError::InternalError(format!("Failed to store shard table: {}", e)))?;

        Ok(())
    }

    /// Load shard table from storage
    pub fn get_stored_shard_table(&self) -> Option<solidb_types::ShardTable> {
        let cf = self.ks.handle(&self.db)?;

        self.db
            .get_ks(&cf, SHARD_TABLE_KEY.as_bytes())
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    }

    /// Check if this collection is sharded
    pub fn is_sharded(&self) -> bool {
        self.get_shard_config().is_some()
    }

    // ==================== Key Helpers ====================

    /// Generate a document key: "doc:<key>"
    pub fn doc_key(key: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(DOC_PREFIX.len() + key.len());
        k.extend_from_slice(DOC_PREFIX.as_bytes());
        k.extend_from_slice(key.as_bytes());
        k
    }

    /// Generate an index metadata key: "idx_meta:<name>"
    pub fn idx_meta_key(name: &str) -> Vec<u8> {
        format!("{}{}", IDX_META_PREFIX, name).into_bytes()
    }

    /// Generate an index entry key: "idx:<name>:<values>:<doc_key>", where
    /// `<values>` is each value's order-preserving encoding
    /// (`codec::encode_key`) in lowercase hex, joined with `_`.
    ///
    /// Written into one buffer: every indexed field of every document write
    /// builds one, and going through a hex `String` per value, a `join` and
    /// a `format!` was several allocations each.
    pub fn idx_entry_key(index_name: &str, values: &[Value], doc_key: &str) -> Vec<u8> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let encoded: Vec<Vec<u8>> = values
            .iter()
            .map(crate::storage::codec::encode_key)
            .collect();
        let value_len: usize =
            encoded.iter().map(|e| 2 * e.len()).sum::<usize>() + encoded.len().saturating_sub(1);
        let mut key =
            Vec::with_capacity(IDX_PREFIX.len() + index_name.len() + value_len + doc_key.len() + 2);
        key.extend_from_slice(IDX_PREFIX.as_bytes());
        key.extend_from_slice(index_name.as_bytes());
        key.push(b':');
        for (i, bytes) in encoded.iter().enumerate() {
            if i > 0 {
                key.push(b'_');
            }
            for b in bytes {
                key.push(HEX[(b >> 4) as usize]);
                key.push(HEX[(b & 0x0f) as usize]);
            }
        }
        key.push(b':');
        key.extend_from_slice(doc_key.as_bytes());
        key
    }

    /// Generate a geo metadata key: "geo_meta:<name>"
    pub fn geo_meta_key(name: &str) -> Vec<u8> {
        format!("{}{}", GEO_META_PREFIX, name).into_bytes()
    }

    /// Generate a geo entry key: "geo:<name>:<doc_key>"
    pub fn geo_entry_key(index_name: &str, doc_key: &str) -> Vec<u8> {
        format!("{}{}:{}", GEO_PREFIX, index_name, doc_key).into_bytes()
    }

    /// Generate a fulltext index metadata key: "ft_meta:<name>"
    pub fn ft_meta_key(name: &str) -> Vec<u8> {
        format!("{}{}", FT_META_PREFIX, name).into_bytes()
    }

    /// Generate a fulltext term mapping key: "ft_term:<index>:<term>:<doc_key>"
    pub fn ft_term_key(index_name: &str, term: &str, doc_key: &str) -> Vec<u8> {
        format!("{}{}:{}:{}", FT_TERM_PREFIX, index_name, term, doc_key).into_bytes()
    }

    /// Generate a fulltext n-gram mapping key: "ft:<index>:<ngram>:<doc_key>"
    pub fn ft_ngram_key(index_name: &str, ngram: &str, doc_key: &str) -> Vec<u8> {
        format!("{}{}:{}:{}", FT_PREFIX, index_name, ngram, doc_key).into_bytes()
    }

    /// Generate a blob chunk key: "blo:<key>:<chunk_index>"
    pub fn blo_chunk_key(key: &str, chunk_index: usize) -> Vec<u8> {
        format!("{}{}:{}", BLO_PREFIX, key, chunk_index).into_bytes()
    }

    /// Build a TTL index metadata key: "ttl_meta:<name>"
    pub fn ttl_meta_key(name: &str) -> Vec<u8> {
        format!("{}{}", TTL_META_PREFIX, name).into_bytes()
    }

    /// Build a TTL expiry index key: "ttl_exp:<ttl_index_name>:<expiry_ts>:<doc_key>".
    ///
    /// Its own top-level prefix, outside `doc:` (audit H8), and the timestamp
    /// is zero-padded to 20 digits so lexicographic order is numeric order and
    /// the reaper can stop at the first unexpired entry.
    pub fn ttl_expiry_key(ttl_index_name: &str, expiry_timestamp: u64, doc_key: &str) -> Vec<u8> {
        format!(
            "{}{}:{:020}:{}",
            TTL_EXPIRY_PREFIX, ttl_index_name, expiry_timestamp, doc_key
        )
        .into_bytes()
    }

    /// TTL expiry index prefix for one index: "ttl_exp:<ttl_index_name>:"
    pub fn ttl_expiry_prefix(ttl_index_name: &str) -> Vec<u8> {
        format!("{}{}:", TTL_EXPIRY_PREFIX, ttl_index_name).into_bytes()
    }

    /// Prefix of the pre-H8 expiry entries for one index:
    /// "doc:ttl_exp::<ttl_index_name>:". Read-only — see `LEGACY_TTL_EXPIRY_PREFIX`.
    pub fn legacy_ttl_expiry_prefix(ttl_index_name: &str) -> Vec<u8> {
        format!("{}:{}:", LEGACY_TTL_EXPIRY_PREFIX, ttl_index_name).into_bytes()
    }

    /// Create vector index metadata key: "vec_meta:<name>"
    pub fn vec_meta_key(name: &str) -> Vec<u8> {
        format!("{}{}", VEC_META_PREFIX, name).into_bytes()
    }

    /// Create vector index data key: "vec_data:<name>"
    pub fn vec_data_key(name: &str) -> Vec<u8> {
        format!("{}{}", VEC_DATA_PREFIX, name).into_bytes()
    }
}

#[must_use = "the cache is invalidated when this value drops"]
pub struct InvalidateOnExit<'a>(&'a Collection);

impl Drop for InvalidateOnExit<'_> {
    fn drop(&mut self) {
        self.0.invalidate_cached_queries();
    }
}

impl Collection {
    /// Drop every cached query result that read this collection. For the
    /// changes that bypass [`Self::emit_change`] yet alter what a query
    /// returns: truncate, and creating or dropping an index (FULLTEXT on a
    /// collection without a fulltext index answers `[]`, which is cached).
    pub fn invalidate_cached_queries(&self) {
        self.invalidate_for_write();
        // Nothing says which documents: what traversals keep of the
        // collection goes as a whole (`storage::kept`).
        self.ks.state().bump_coarse_generation();
    }

    /// What every write to the collection invalidates, whichever way it is
    /// announced.
    fn invalidate_for_write(&self) {
        crate::storage::query_cache::invalidate_collection("", &self.name);
        // Same moments, same reason: what the index holds may have changed.
        super::index_meta::bump_write_generation(&self.db, &self.name);
        // And what a transaction that read a range of it has to compare.
        self.ks.state().bump_write_generation();
    }

    /// Attach a statement's counters to this handle alone.
    pub fn set_document_reads(&mut self, reads: Arc<crate::storage::keyspace::DocumentReads>) {
        self.ks.reads = Some(reads);
    }

    /// This collection, its reads recorded on `tracker` (a transaction at
    /// `repeatable_read` or `serializable`; see `keyspace::ReadTracker`).
    pub fn tracked(&self, tracker: Arc<crate::storage::keyspace::ReadTracker>) -> Self {
        let mut tracked = self.clone();
        tracked.ks = self.ks.tracked(tracker);
        tracked
    }

    /// The transaction reading through this handle got an answer that did
    /// not come from the stored keys (a cached count, an in-memory index):
    /// hold it to the range rule.
    pub fn note_range_read(&self) {
        if let Some(tracker) = self.ks.tracker() {
            tracker.mark_ranged();
        }
    }

    /// [`Self::invalidate_cached_queries`] when the returned guard drops, so
    /// an index DDL invalidates on every exit — success, `?`, or a failed
    /// backfill — and after its last change, never before it. Bind it to a
    /// name (`let _invalidate`); `let _ = …` drops it at once.
    pub fn invalidate_cached_queries_on_exit(&self) -> InvalidateOnExit<'_> {
        InvalidateOnExit(self)
    }

    /// Publish a change event, dropping cached query results for this
    /// collection first. Every document write funnels through here, so the
    /// write paths outside the HTTP handlers (replication apply, TTL expiry,
    /// Lua, streams, the queue) invalidate the cache too (audit P2).
    pub fn emit_change(
        &self,
        event: ChangeEvent,
    ) -> Result<usize, tokio::sync::broadcast::error::SendError<ChangeEvent>> {
        self.invalidate_for_write();
        self.column_blocks_wrote(crate::storage::blocks::Wrote::Key(&event.key), false);
        // One document: traversals forget what they kept of it, and of its
        // ends when it is an edge, rather than everything.
        let is_edge = self.collection_type.read().as_str() == "edge";
        if !crate::storage::kept::changed(self.ks.state(), &self.name, is_edge, &event) {
            self.ks.state().bump_coarse_generation();
        }
        if let Some(hook) = crate::storage::change_hook::hook_for(&self.db, &self.name) {
            hook.changed(&self.name, &event);
        }
        self.change_sender.send(event)
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use serde_json::json;

    /// The index entry key as it was built before: a hex `String` per value,
    /// joined, then formatted.
    fn formatted(index_name: &str, values: &[Value], doc_key: &str) -> Vec<u8> {
        let encoded: Vec<String> = values
            .iter()
            .map(|v| hex::encode(crate::storage::codec::encode_key(v)))
            .collect();
        format!(
            "{}{}:{}:{}",
            IDX_PREFIX,
            index_name,
            encoded.join("_"),
            doc_key
        )
        .into_bytes()
    }

    #[test]
    fn idx_entry_key_is_unchanged() {
        let cases: Vec<Vec<Value>> = vec![
            vec![],
            vec![json!(null)],
            vec![json!(true), json!(false)],
            vec![json!(0), json!(-1.5), json!(u64::MAX), json!(i64::MIN)],
            vec![json!("pending")],
            vec![json!("ünïcode ✓"), json!("")],
            vec![json!([1, "a", null]), json!({"b": {"c": 2}})],
        ];
        for values in cases {
            for doc_key in ["o0000001", "", "k:with:colons"] {
                assert_eq!(
                    Collection::idx_entry_key("idx_status", &values, doc_key),
                    formatted("idx_status", &values, doc_key),
                    "{values:?} {doc_key}"
                );
            }
        }
    }
}
