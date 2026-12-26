use dashmap::DashMap;

use super::kv::Kv as DB;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use super::collection::Collection;
use super::database::Database;
use super::pending_drops::{Claim, PendingCfDrops};
use crate::error::{DbError, DbResult};
use crate::transaction::manager::TransactionManager;
use solidb_types::ClusterConfig;

/// Metadata column family name
pub const META_CF: &str = "_meta";

/// `_meta` key written by [`StorageEngine::flush_all_stats`] once every
/// collection's cached count is durable, and deleted by
/// [`StorageEngine::initialize`] the moment it is observed.
///
/// Its presence at startup means the previous run shut down gracefully, so the
/// on-disk counts can be trusted and the full recount skipped. Its absence —
/// a crash, a kill, or a first boot — triggers the recount. Deleting it during
/// startup is what makes a crash *after* a clean start still recount.
pub(crate) const CLEAN_SHUTDOWN_KEY: &str = "shutdown:clean";

/// What the marker holds. `1`, written up to 3.11.2, is not trusted: 3.11.1
/// and 3.11.2 set it over counts and vector indexes they had not written
/// (card #1407). The first start after an update recounts once.
const CLEAN_SHUTDOWN: &[u8] = b"2";

pub use solidb_kv::profile::{profile, set_engine_profile, EngineProfile};

/// The main storage engine, over solistore
///
/// Uses lock-free reads: the engine's handle is thread-safe for concurrent reads.
/// Writes are coordinated via the engine's own ordering and KvBatch operations.
/// Only column family creation/deletion requires explicit locking.
pub struct StorageEngine {
    /// The engine - thread-safe for reads, internal locking for writes
    db: Arc<DB>,
    /// Lock for column family operations (create/delete)
    cf_lock: Arc<RwLock<()>>,
    /// Database path for reopening
    path: std::path::PathBuf,
    /// Cached collection handles (DashMap for lock-free concurrent access)
    collections: Arc<DashMap<String, Collection>>,
    /// Cached database handles (DashMap for lock-free concurrent access)
    databases: Arc<DashMap<String, Database>>,
    /// Cluster configuration (if running in cluster mode)
    cluster_config: Option<ClusterConfig>,
    /// Transaction manager, created on first use. Shared by every clone:
    /// each clone used to copy the `Option` it saw at clone time, so clones
    /// taken before initialisation each built their own manager — separate
    /// lock tables and active-transaction maps over the same data. A
    /// `OnceCell` also closes the check-then-set race in
    /// `initialize_transactions` (audit M7).
    transaction_manager: Arc<once_cell::sync::OnceCell<Arc<TransactionManager>>>,
    /// Column families scheduled for background drop (see `pending_drops`)
    pending_cf_drops: Arc<PendingCfDrops>,
    /// Cloned with the engine, and by nothing else. `Drop` runs once per
    /// clone, so this is how the *last* live handle recognises itself and
    /// takes on teardown work that must happen exactly once — joining the
    /// background CF droppers. `Arc<PendingCfDrops>`'s own count cannot serve:
    /// the dropper threads and every `Database` hold one too.
    liveness: Arc<()>,
    /// The thread that writes driver commits in groups, started on first
    /// use (`group_commit`).
    committer: Arc<once_cell::sync::OnceCell<super::group_commit::GroupCommitter>>,
}

impl Clone for StorageEngine {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            cf_lock: self.cf_lock.clone(),
            path: self.path.clone(),
            collections: self.collections.clone(),
            databases: self.databases.clone(),
            cluster_config: self.cluster_config.clone(),
            transaction_manager: Arc::clone(&self.transaction_manager),
            pending_cf_drops: self.pending_cf_drops.clone(),
            liveness: Arc::clone(&self.liveness),
            committer: Arc::clone(&self.committer),
        }
    }
}

impl std::fmt::Debug for StorageEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageEngine")
            .field("path", &self.path)
            .finish()
    }
}

impl StorageEngine {
    /// Create a new storage engine
    pub fn new<P: AsRef<Path>>(data_dir: P) -> DbResult<Self> {
        let path = data_dir.as_ref().to_path_buf();

        let db = super::kv::open(&path, &[META_CF, super::keyspace::SHARED_CF])
            .map_err(|e| DbError::InternalError(format!("Failed to open the database: {}", e)))?;

        let engine = Self {
            db: Arc::new(db),
            cf_lock: Arc::new(RwLock::new(())),
            path,
            collections: Arc::new(DashMap::new()),
            databases: Arc::new(DashMap::new()),
            cluster_config: None,
            transaction_manager: Arc::new(once_cell::sync::OnceCell::new()),
            pending_cf_drops: PendingCfDrops::new(),
            liveness: Arc::new(()),
            committer: Arc::default(),
        };
        // A delete that cascades reaches other collections by their name.
        super::foreign_keys::register_engine(
            &engine.db,
            &engine.databases,
            &engine.collections,
            &engine.pending_cf_drops,
        );
        Ok(engine)
    }

    /// Create a new storage engine with cluster configuration
    pub fn with_cluster_config<P: AsRef<Path>>(
        data_dir: P,
        config: ClusterConfig,
    ) -> DbResult<Self> {
        let mut engine = Self::new(data_dir)?;
        engine.cluster_config = Some(config);
        Ok(engine)
    }

    /// Get the cluster configuration
    pub fn cluster_config(&self) -> Option<&ClusterConfig> {
        self.cluster_config.as_ref()
    }

    /// Check if running in cluster mode
    pub fn is_cluster_mode(&self) -> bool {
        self.cluster_config
            .as_ref()
            .map(|c| c.is_cluster_mode())
            .unwrap_or(false)
    }

    /// Get node ID (returns "standalone" if not in cluster mode)
    pub fn node_id(&self) -> &str {
        self.cluster_config
            .as_ref()
            .map(|c| c.node_id.as_str())
            .unwrap_or("standalone")
    }

    /// Get the data directory path
    pub fn data_dir(&self) -> &str {
        self.path.to_str().unwrap_or("./data")
    }

    /// Create a consistent physical snapshot of the whole instance at `target`.
    ///
    /// This is the only physical backup mechanism: `solidb-dump` is a *logical*
    /// export, which is an order of magnitude larger on disk, far slower to
    /// restore, and offers no point-in-time consistency across collections.
    ///
    /// Scope is the entire engine instance — every database and collection —
    /// because they all share one instance, with a column family per
    /// collection. There is no per-database checkpoint; use `solidb-dump` when
    /// you need a single database or cross-version portability.
    ///
    /// The engine hard-links table files where the target is on the same
    /// filesystem, so the snapshot is near-instant and initially costs almost
    /// no extra space. It diverges from the live database as compaction
    /// rewrites files, so a checkpoint on the same volume is *not* protection
    /// against losing that volume — copy it off afterwards.
    ///
    /// `target` must not already exist; the engine refuses to write into an
    /// existing directory.
    pub fn create_checkpoint<P: AsRef<Path>>(&self, target: P) -> DbResult<()> {
        let target = target.as_ref();

        if target.exists() {
            return Err(DbError::BadRequest(format!(
                "checkpoint target '{}' already exists",
                target.display()
            )));
        }

        // Flush memtables first so the checkpoint reflects recent writes
        // without depending on WAL replay at restore time.
        if let Err(e) = self.flush() {
            tracing::warn!("checkpoint: flush before snapshot failed: {}", e);
        }

        self.db.checkpoint(target).map_err(|e| {
            DbError::InternalError(format!(
                "Failed to create checkpoint at '{}': {}",
                target.display(),
                e
            ))
        })?;

        tracing::info!("Created checkpoint at {}", target.display());
        Ok(())
    }

    /// Initialize the storage engine with default _system database
    pub fn initialize(&self) -> DbResult<()> {
        // Column families a previous run scheduled for dropping must read as
        // deleted before anything adopts or migrates them: the registry
        // backfill would otherwise re-register a deleted collection whose
        // drop never ran, and the migration would copy it back to life. The
        // drops themselves are resumed at the end.
        self.pending_cf_drops.resume_from_meta(&self.db);

        // First of all, before anything reads a collection: move any 1.x
        // collections into the shared keyspace (see `keyspace_migration`).
        // Their old column families are scheduled for a background drop,
        // which the resume below picks up.
        if let Some(report) =
            super::keyspace_migration::run(&self.db, &self.pending_cf_drops, &self.path)?
        {
            if !report.failed.is_empty() {
                tracing::warn!(
                    "{} collections could not be migrated and stay in their own column \
                     families; retried at the next start",
                    report.failed.len()
                );
            }
        }

        // Indexes written by an older key codec (card #1190): rebuilt where
        // one of their values has a new key, before anything reads them.
        self.upgrade_index_codecs();

        // Whether the last stop was clean or not: a build may be running
        // when the server is asked to stop.
        self.finish_interrupted_index_builds();

        // Check if _system database exists
        let databases = self.list_databases();
        if !databases.contains(&"_system".to_string()) {
            // Create _system database
            self.create_database("_system".to_string())?;
        }

        // Ensure _config collection exists in _system (for cluster peer discovery)
        if let Ok(system_db) = self.get_database("_system") {
            if system_db.get_collection("_config").is_err() {
                let _ = system_db.create_collection("_config".to_string(), None);
            }
        }

        // Recalculate document counts for all collections, but only when the
        // previous run did not shut down cleanly — this walks every `doc:` key
        // of every collection, which on an instance with ~900 collections was
        // the bulk of a 22-33s startup (RocksDB's own open measured 1.8s).
        if self.take_clean_shutdown_marker() {
            tracing::info!("Clean shutdown detected — trusting persisted document counts");
        } else {
            self.recalculate_all_counts();
            // Vector indexes are persisted on a throttle: after a crash the
            // copy on disk lacks its last window of writes (card #1200).
            self.rebuild_all_vector_indexes();
        }

        // Documents still awaiting an embedding: their markers are on disk,
        // the worker's "any work?" gauge is in memory. Started at zero, it
        // kept the worker on its fast path, so what a restart (clean or
        // not) left pending was embedded only once some later write marked
        // a document (card #1186).
        self.count_pending_embeds();

        // Adopt any column family with no registry entry — created by a
        // pre-registry binary, or by a run that crashed between `create_cf`
        // and the entry write. This is what lets listing trust the registry.
        let pending = self.pending_cf_drops.clone();
        super::collection_registry::backfill(&self.db, |cf| pending.contains(cf));

        // Reclaim column families left by deleted collections once their
        // reuse grace expires (see `pending_drops::ensure_reaper`).
        PendingCfDrops::ensure_reaper(self.db.clone(), self.pending_cf_drops.clone());
        // Compacts the ranges of dropped shared-layout collections, resuming
        // any markers a crash left behind.
        super::keyspace_gc::ensure_started(&self.db);

        // Resume column-family drops interrupted by a previous shutdown/crash
        let resumed = self.pending_cf_drops.resume_from_meta(&self.db);
        if !resumed.is_empty() {
            tracing::info!(
                "Resuming {} interrupted column-family drops in the background",
                resumed.len()
            );
            PendingCfDrops::spawn_dropper(self.db.clone(), self.pending_cf_drops.clone(), resumed);
        }

        Ok(())
    }

    /// Finish the index builds the last run was stopped in, before anything
    /// reads a half-built index (`collection::index_builds`). One that fails
    /// is logged and tried again at the next start.
    fn finish_interrupted_index_builds(&self) {
        use super::collection::index_builds;
        for (record, name, indexes) in index_builds::interrupted(&self.db) {
            let started = crate::storage::Instant::now();
            let finished = match self.system_collection(&name) {
                Ok(collection) => collection.finish_index_builds(&record, &indexes),
                // Dropped since.
                Err(DbError::CollectionNotFound(_)) => Ok(0),
                Err(e) => Err(e),
            };
            match finished {
                Ok(n) => {
                    index_builds::recovered(&self.db, &record);
                    if n > 0 {
                        tracing::info!(
                            collection = %name,
                            "finished {n} index build(s) the last stop had interrupted in {:?}",
                            started.elapsed()
                        );
                    }
                }
                Err(e) => tracing::error!(
                    collection = %name,
                    indexes = ?indexes,
                    error = %e,
                    "an interrupted index build could not be finished: no query uses the \
                     index; drop it and create it again"
                ),
            }
        }
    }

    /// [`Collection::upgrade_index_codec`] on every collection. A collection
    /// that fails is logged and left as it was: its indexes still answer as
    /// they did, and the next start tries again.
    fn upgrade_index_codecs(&self) {
        let started = crate::storage::Instant::now();
        let mut rebuilt = 0;
        for db_name in self.list_databases() {
            let Ok(db) = self.get_database(&db_name) else {
                continue;
            };
            for coll_name in db.list_collections() {
                let Ok(coll) = db.get_collection(&coll_name) else {
                    continue;
                };
                match coll.upgrade_index_codec() {
                    Ok(n) => rebuilt += n,
                    Err(e) => tracing::warn!(
                        database = %db_name,
                        collection = %coll_name,
                        error = %e,
                        "could not bring the indexes to the current key codec; retried at the next start"
                    ),
                }
            }
        }
        if rebuilt > 0 {
            tracing::info!(
                "{rebuilt} indexes rebuilt for key codec {} in {:?}",
                super::codec::CODEC_VERSION,
                started.elapsed()
            );
        }
    }

    /// [`Collection::rebuild_vector_indexes`] on every collection that has a
    /// vector index.
    /// Add the embedding markers on disk to the process-wide gauge: one
    /// prefix seek per collection.
    fn count_pending_embeds(&self) {
        let mut found = 0u64;
        for db_name in self.list_databases() {
            let Ok(db) = self.get_database(&db_name) else {
                continue;
            };
            for coll_name in db.list_collections() {
                if let Ok(coll) = db.system_collection(&coll_name) {
                    found += coll.count_embed_pending() as u64;
                }
            }
        }
        if found > 0 {
            super::collection::vector::note_pending_embeds(found);
            tracing::info!("{found} documents still await an embedding");
        }
    }

    fn rebuild_all_vector_indexes(&self) {
        let started = crate::storage::Instant::now();
        let mut rebuilt = 0;
        for db_name in self.list_databases() {
            let Ok(db) = self.get_database(&db_name) else {
                continue;
            };
            for coll_name in db.list_collections() {
                if let Ok(coll) = db.system_collection(&coll_name) {
                    rebuilt += coll.rebuild_vector_indexes_at_start();
                }
            }
        }
        if rebuilt > 0 {
            tracing::info!(
                "unclean shutdown: {rebuilt} vector indexes rebuilt from the documents in {:?}",
                started.elapsed()
            );
        }
    }

    /// Read and clear the clean-shutdown marker.
    ///
    /// Returns whether it was set to [`CLEAN_SHUTDOWN`]. Always clears it, so
    /// a crash later in this run leaves no stale marker for the next startup
    /// to trust.
    fn take_clean_shutdown_marker(&self) -> bool {
        let Some(meta_cf) = self.db.cf_handle(META_CF) else {
            return false;
        };
        let Ok(Some(marker)) = self.db.get_cf(&meta_cf, CLEAN_SHUTDOWN_KEY.as_bytes()) else {
            return false;
        };
        if let Err(e) = self.db.delete_cf(&meta_cf, CLEAN_SHUTDOWN_KEY.as_bytes()) {
            // Leaving it set would let the *next* start skip the recount
            // after a crash, so treat a failed delete as unclean.
            tracing::warn!("Failed to clear the clean-shutdown marker: {}", e);
            return false;
        }
        marker[..] == *CLEAN_SHUTDOWN
    }

    /// Record that every collection's cached count is durable on disk.
    fn set_clean_shutdown_marker(&self) {
        let Some(meta_cf) = self.db.cf_handle(META_CF) else {
            return;
        };
        if let Err(e) = self
            .db
            .put_cf(&meta_cf, CLEAN_SHUTDOWN_KEY.as_bytes(), CLEAN_SHUTDOWN)
        {
            tracing::warn!("Failed to record a clean shutdown: {}", e);
        }
    }

    /// Recalculate document counts for all collections
    /// Called on startup to ensure counts are accurate after potential crashes
    pub fn recalculate_all_counts(&self) {
        let databases = self.list_databases();
        let mut total_collections = 0;

        for db_name in databases {
            if let Ok(database) = self.get_database(&db_name) {
                let collections = database.list_collections();
                for coll_name in collections {
                    if let Ok(collection) = database.system_collection(&coll_name) {
                        collection.recalculate_count();
                        total_collections += 1;
                    }
                }
            }
        }

        if total_collections > 0 {
            tracing::info!(
                "Recalculated document counts for {} collections",
                total_collections
            );
        }
    }

    /// Flush all collection stats and vector indexes to disk.
    /// Called on shutdown to ensure counts and the throttled vector-index
    /// persistence window are durable across a graceful restart.
    pub fn flush_all_stats(&self) {
        // A count that changes from here on clears the marker set below
        // (card #1084): the server may still be applying writes.
        super::collection::core::begin_closing(&self.db);
        let databases = self.list_databases();

        for db_name in databases {
            if let Ok(database) = self.get_database(&db_name) {
                let collections = database.list_collections();
                for coll_name in collections {
                    if let Ok(collection) = database.system_collection(&coll_name) {
                        collection.flush_stats();
                        // Persist any vector-index changes that the per-write
                        // throttle deferred (see `persist_vector_indexes_throttled`).
                        collection.flush_vector_indexes();
                    }
                }
            }
        }

        // Also flush the engine
        let _ = self.flush();

        // Every cached count is now on disk, so the next startup can trust
        // them instead of walking every `doc:` key. Written *after* the flush
        // so the marker can never outrank the data it vouches for.
        // Not when a write was counted since this began: the marker would
        // vouch for a count without it.
        if !super::collection::core::vouch_if_unchanged(&self.db, || {
            self.set_clean_shutdown_marker()
        }) {
            tracing::info!("Writes landed during the shutdown: the next start recounts");
        }

        tracing::info!("Flushed all collection stats to disk");
    }

    // ==================== Database Operations ====================

    /// Create a new database
    pub fn create_database(&self, name: String) -> DbResult<()> {
        // Validate database name
        if name.is_empty() || name.contains(':') {
            return Err(DbError::InvalidDocument(
                "Invalid database name".to_string(),
            ));
        }

        // Check if database already exists by looking for any collection with this prefix
        let existing_dbs = self.list_databases();
        if existing_dbs.contains(&name) {
            return Err(DbError::CollectionAlreadyExists(format!(
                "Database '{}' already exists",
                name
            )));
        }

        // Store database metadata (the engine is thread-safe for writes)
        let meta_cf = self.db.cf_handle(META_CF).expect("META_CF should exist");
        let db_key = format!("db:{}", name);
        self.db
            .put_cf(&meta_cf, db_key.as_bytes(), b"1")
            .map_err(|e| DbError::InternalError(format!("Failed to create database: {}", e)))?;

        Ok(())
    }

    /// Delete a database and all its collections.
    ///
    /// The database is removed from metadata immediately; the per-collection
    /// column-family drops run on a background thread. Each `drop_cf`
    /// rewrites + fsyncs the entire OPTIONS file (one section per CF), so on
    /// an instance with many CFs dropping a database inline would block the
    /// request for `collections × hundreds-of-ms` (measured: 18s for 25
    /// collections at ~1800 CFs). See `storage::pending_drops`.
    pub fn delete_database(&self, name: &str) -> DbResult<()> {
        // Prevent deletion of _system database
        if name == "_system" {
            return Err(DbError::InvalidDocument(
                "Cannot delete _system database".to_string(),
            ));
        }

        // Ensure the database exists
        if !self.list_databases().contains(&name.to_string()) {
            return Err(DbError::CollectionNotFound(format!(
                "Database '{}' not found",
                name
            )));
        }

        // Every CF belonging to this database (document + columnar), minus
        // any already scheduled by a previous drop of the same name
        let prefix = format!("{}:", name);
        let doomed: Vec<String> = self
            .db
            .cf_names()
            .into_iter()
            .filter(|cf| cf.starts_with(&prefix) && !self.pending_cf_drops.contains(cf))
            .collect();

        // Atomically delete the `db:{name}` metadata key and persist a
        // `pending_drop:` marker per CF, then drop the CFs in the background.
        // Markers survive a crash and are resumed by `initialize`.
        let db_key = format!("db:{}", name);
        self.pending_cf_drops.schedule(&self.db, &db_key, &doomed)?;

        // Remove from cache
        self.databases.remove(name);
        // Its foreign keys went with it.
        super::foreign_keys::forget_database(&self.db, name);

        // Purge stale Collection handles for this database. A cached handle
        // resolves its CF by name at use time, so once the background dropper
        // removes the CF any holder of the cached handle panics ("Column
        // family should exist") on its next operation — observed killing
        // in-flight connections when a database is dropped and immediately
        // recreated (e.g. test suites, CREATE MATERIALIZED VIEW on the
        // recreated db touching the doomed `_views` CF).
        self.collections
            .retain(|cf_name, _| !cf_name.starts_with(&prefix));

        PendingCfDrops::spawn_dropper(self.db.clone(), self.pending_cf_drops.clone(), doomed);

        // Every shared-layout collection of the database: one range delete.
        // After the registry entries are gone, so a crash in between leaves
        // unreachable data (reclaimed by the next drop of the range), never a
        // collection whose data vanished under it.
        let dropped = {
            let _catalog = super::collection_registry::catalog_lock();
            super::collection_registry::drop_database_keyspaces(&self.db, name)
        };

        // Cached query results are keyed by database *name*: left in place, a
        // database recreated under this name would be answered with the
        // dropped one's rows until a write to each collection evicted them.
        // Last, once the data and registry entries are gone, and whether or
        // not the range delete succeeded: a query that started earlier still
        // found the collections and read the old rows, and its result must
        // not survive the drop. Done here rather than in the handlers so every
        // path that drops a database (HTTP, driver protocol, replication
        // apply) is covered.
        super::query_cache::invalidate_database(name);

        dropped.map(|_| ())
    }

    /// Rename database `from` to `to`.
    ///
    /// Collections keep their keyspaces (keys carry the database's numeric
    /// id, not its name), so this is one `_meta` write: the database's key,
    /// its id and its collection records move to the new name. Handles and
    /// cached results under the old name are then forgotten; a write already
    /// holding a handle lands in the same keyspace, so it is not lost.
    ///
    /// Refused for `_system`, an invalid or taken `to`, and a database that
    /// still has a collection outside the shared keyspace (a 1.x column
    /// family is named after its database). Grants naming the database live
    /// in `_system` and are the server's to move.
    pub fn rename_database(&self, from: &str, to: &str) -> DbResult<()> {
        if from == "_system" || to == "_system" {
            return Err(DbError::InvalidDocument(
                "Cannot rename the _system database".to_string(),
            ));
        }
        if to.is_empty() || to.contains(':') {
            return Err(DbError::InvalidDocument(
                "Invalid database name".to_string(),
            ));
        }
        if from == to {
            return Err(DbError::BadRequest(
                "The new name is the database's current name".to_string(),
            ));
        }

        {
            let _catalog = super::collection_registry::catalog_lock();
            let databases = self.list_databases();
            if !databases.iter().any(|db| db == from) {
                return Err(DbError::CollectionNotFound(format!(
                    "Database '{}' not found",
                    from
                )));
            }
            if databases.iter().any(|db| db == to) {
                return Err(DbError::CollectionAlreadyExists(format!(
                    "Database '{}' already exists",
                    to
                )));
            }
            let prefix = format!("{}:", from);
            let mut legacy = super::collection_registry::legacy_collections(&self.db, from);
            legacy.extend(
                self.db
                    .cf_names()
                    .into_iter()
                    .filter(|cf| cf.starts_with(&prefix) && !self.pending_cf_drops.contains(cf))
                    .filter_map(|cf| cf.strip_prefix(&prefix).map(str::to_string)),
            );
            legacy.sort();
            legacy.dedup();
            if !legacy.is_empty() {
                return Err(DbError::BadRequest(format!(
                    "Database '{}' cannot be renamed: collection(s) {} still use the 1.x layout \
                     (restart the server to finish the keyspace migration)",
                    from,
                    legacy.join(", ")
                )));
            }
            // Leftover column families of an earlier database of the new name,
            // still being dropped, would be taken for collections of this one.
            let to_prefix = format!("{}:", to);
            if self
                .db
                .cf_names()
                .iter()
                .any(|cf| cf.starts_with(&to_prefix))
            {
                return Err(DbError::BadRequest(format!(
                    "Database '{}' was dropped and is still being removed; try again shortly",
                    to
                )));
            }
            super::collection_registry::rename_database(&self.db, from, to)?;
        }

        self.databases.remove(from);
        self.databases.remove(to);
        let prefix = format!("{}:", from);
        self.collections
            .retain(|cf_name, _| !cf_name.starts_with(&prefix));
        super::foreign_keys::forget_database(&self.db, from);
        super::foreign_keys::forget_database(&self.db, to);
        super::query_cache::invalidate_database(from);
        super::query_cache::invalidate_database(to);
        Ok(())
    }

    /// List all databases
    pub fn list_databases(&self) -> Vec<String> {
        // Lock-free read - the engine is thread-safe
        let meta_cf = match self.db.cf_handle(META_CF) {
            Some(cf) => cf,
            None => return vec![],
        };

        let prefix = "db:";
        let iter = self.db.prefix_iterator_cf(&meta_cf, prefix);
        super::collection_registry::keys_under(iter, prefix)
            .into_iter()
            .filter_map(|key| key.strip_prefix(prefix).map(|s| s.to_string()))
            .collect()
    }

    /// Get a database handle (cached for consistent collection counters)
    pub fn get_database(&self, name: &str) -> DbResult<Database> {
        // Check cache first (DashMap allows concurrent read without locking)
        if let Some(database) = self.databases.get(name) {
            return Ok(database.clone());
        }

        // Verify database exists
        let databases = self.list_databases();
        if !databases.contains(&name.to_string()) {
            return Err(DbError::CollectionNotFound(format!(
                "Database '{}' not found",
                name
            )));
        }

        // Create and cache the database
        let database = Database::new(
            name.to_string(),
            self.db.clone(),
            self.pending_cf_drops.clone(),
        )
        .with_engine_cache(self.collections.clone());
        // The first one stays: each has its own cache of collection handles,
        // and a collection must have one handle (its count lives there).
        Ok(self
            .databases
            .entry(name.to_string())
            .or_insert(database)
            .clone())
    }

    // ==================== Legacy Collection Operations (for backward compatibility) ====================

    pub fn is_physical_shard(&self, database: &str, name: &str) -> bool {
        solidb_types::shard::physical_shard_name(name)
            && self
                .get_database(database)
                .is_ok_and(|db| db.is_physical_shard(name))
    }

    /// Publish the new keyspace, its complete contents and its protected
    /// catalog row atomically. No cleanup by name on an error.
    pub fn create_materialized_view(
        &self,
        name: &str,
        rows: Vec<serde_json::Value>,
        mut metadata: serde_json::Value,
    ) -> DbResult<()> {
        use super::keyspace::{KsBatchExt, KsId};
        let (db, short) = name
            .split_once(':')
            .ok_or_else(|| DbError::BadRequest("Expected a qualified view name".into()))?;
        if !super::collection_registry::shared_layout_enabled(&self.db) {
            return Err(DbError::OperationNotSupported(
                "Materialized views require shared keyspaces".into(),
            ));
        }
        let views = self.system_collection(&format!("{db}:_views"))?;
        let data = Collection::prepare_view_data(name, rows)?;
        {
            let _guard = super::collection_registry::catalog_lock();
            if super::collection_registry::keyspace_of(&self.db, name, |n| {
                self.pending_cf_drops.contains(n)
            })
            .is_some()
            {
                return Err(DbError::CollectionAlreadyExists(short.into()));
            }
            let (ks, mut batch) =
                super::collection_registry::stage_shared(&self.db, name, "document")?;
            let KsId::Shared(id) = ks.id() else {
                unreachable!()
            };
            metadata["backing_id"] = serde_json::json!(id);
            let cf = ks.live(&self.db, name)?;
            batch.put_ks(&cf, b"_sys:view", b"1");
            for (key, value) in data {
                batch.put_ks(&cf, key, value);
            }
            views.publish_view(metadata, batch)?;
        }
        super::cf_ops::record_keyspace_create();
        self.collections.remove(name);
        self.evict_database_cached_collection(name);
        super::collection::index_meta::invalidate_index_meta(&self.db, name);
        Ok(())
    }

    /// Create a new collection (column family)
    pub fn create_collection(&self, name: String, collection_type: Option<String>) -> DbResult<()> {
        // Default to "document" if not specified
        let type_ = collection_type.unwrap_or_else(|| "document".to_string());

        if super::collection_registry::shared_layout_enabled(&self.db) {
            {
                let _catalog = super::collection_registry::catalog_lock();
                if super::collection_registry::get(&self.db, &name).is_some()
                    || (self.db.cf_handle(&name).is_some()
                        && !self.pending_cf_drops.contains(&name))
                {
                    return Err(DbError::CollectionAlreadyExists(name));
                }
                super::collection_registry::create_shared(&self.db, &name, &type_)?;
            }
            self.collections.remove(&name);
            self.evict_database_cached_collection(&name);
            super::collection::index_meta::invalidate_index_meta(&self.db, &name);
            return Ok(());
        }

        // Legacy layout: create the column family - requires exclusive lock
        {
            let _cf_guard = self.cf_lock.write().unwrap();

            // The CF may be a leftover from a dropped database still awaiting
            // its background drop — claim it and recreate fresh instead of
            // failing with "already exists" or, worse, leaving the new
            // collection on a doomed CF the background dropper then removes.
            // (Mirrors Database::create_collection.)
            let mut reused = false;
            match self.pending_cf_drops.claim_for_recreate(&name) {
                Claim::Claimed => {
                    // Wipe and reuse rather than drop and recreate: the pair
                    // costs two full OPTIONS rewrites to end up where it
                    // started. Falls back to the drop if the wipe fails,
                    // rather than handing out a CF that may still hold the
                    // previous incarnation's data.
                    if self.db.cf_handle(&name).is_some() {
                        match super::cf_ops::wipe_cf(&self.db, &name) {
                            Ok(()) => {
                                reused = true;
                                super::cf_ops::record_reuse();
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Reusing column family '{}' failed ({}); dropping it instead",
                                    name,
                                    e
                                );
                                if let Err(e) = super::cf_ops::timed(|| self.db.drop_cf(&name)) {
                                    self.pending_cf_drops.release_claim(&name);
                                    return Err(DbError::InternalError(format!(
                                        "Failed to reclaim pending collection: {}",
                                        e
                                    )));
                                }
                            }
                        }
                    }
                    self.pending_cf_drops.complete(&self.db, &name);
                }
                Claim::InProgress => {
                    // The background dropper is dropping this exact CF right
                    // now — wait for it to finish, then create fresh below.
                    self.pending_cf_drops
                        .wait_until_dropped(&name, std::time::Duration::from_secs(30))?;
                }
                Claim::NotPending => {
                    // Check inside lock to avoid TOCTOU race when multiple
                    // threads try to create the same collection concurrently
                    if self.db.cf_handle(&name).is_some() {
                        return Err(DbError::CollectionAlreadyExists(name));
                    }
                }
            }

            if !reused {
                // MultiThreaded mode: create_cf takes &self and synchronizes internally
                super::cf_ops::timed(|| self.db.create_cf(&name)).map_err(|e| {
                    DbError::InternalError(format!("Failed to create collection: {}", e))
                })?;
            }
        }

        // A cached handle from the pre-drop incarnation of this CF must not
        // shadow the fresh one — in this cache or the owning database's.
        self.collections.remove(&name);
        self.evict_database_cached_collection(&name);
        super::collection::index_meta::invalidate_index_meta(&self.db, &name);

        // Persist collection type (lock-free, thread-safe)
        if let Some(cf) = self.db.cf_handle(&name) {
            self.db
                .put_cf(&cf, "_stats:type".as_bytes(), type_.as_bytes())
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to set collection type: {}", e))
                })?;
        }

        // Register last, so an entry never outruns its column family.
        if let Err(e) = super::collection_registry::record(&self.db, &name, &type_) {
            tracing::warn!(
                "Collection '{}' created but not registered ({}); \
                 the next startup will adopt it",
                name,
                e
            );
        }

        Ok(())
    }

    /// Get a collection by a name that came from a caller (legacy method -
    /// checks both database-prefixed and plain names).
    ///
    /// Refuses the credential collections, for the same reason as
    /// [`Database::get_collection`] (SEC-176). This level needs its own guard:
    /// the transactional handlers resolve caller-supplied collection names
    /// here rather than through a `Database`, so guarding only the `Database`
    /// accessor left `/transaction/{tx}/document/_env/...` open — and because
    /// an unqualified name falls back to `_system:{name}` below, that reached
    /// the *instance-wide* credentials from any database.
    pub fn get_collection(&self, name: &str) -> DbResult<Collection> {
        if crate::storage::is_protected_collection(name) {
            return Err(crate::storage::protected_collection_error(name));
        }
        self.system_collection(name)
    }

    /// Unrestricted variant of [`Self::get_collection`], for server-side code
    /// applying already-authorized work (e.g. committing a transaction's
    /// operations). Never pass a caller-supplied name to this.
    pub fn system_collection(&self, name: &str) -> DbResult<Collection> {
        // A CF scheduled for background drop must read as already deleted —
        // serving it (cached or fresh) hands out a handle whose CF can vanish
        // mid-operation.
        if self.pending_cf_drops.contains(name)
            && !super::collection_registry::is_shared(&self.db, name)
        {
            self.collections.remove(name);
            return Err(DbError::CollectionNotFound(name.to_string()));
        }

        // Check cache first (DashMap allows concurrent read without locking)
        if let Some(collection) = self.collections.get(name) {
            return Ok(collection.clone());
        }

        // First, try the exact name (for backward compatibility or direct
        // access), then the `_system` database.
        let pending = &self.pending_cf_drops;
        let resolve = |n: &str| {
            super::collection_registry::keyspace_of(&self.db, n, |cf| pending.contains(cf))
        };
        let (actual_name, ks) = if let Some(ks) = resolve(name) {
            (name.to_string(), ks)
        } else {
            let system_name = format!("_system:{}", name);
            match resolve(&system_name) {
                Some(ks) => (system_name, ks),
                None => {
                    self.collections.remove(&system_name);
                    return Err(DbError::CollectionNotFound(name.to_string()));
                }
            }
        };

        // Resolve through the owning `Database` so there is exactly one
        // `Collection` — and therefore one `change_sender` — per (database,
        // collection). This used to mint a second instance with its own
        // broadcast channel, so a write arriving through the engine (the
        // `/transaction/{tx}/document/...` endpoints) fired into a ring that no
        // changefeed subscriber was listening to.
        //
        // A CF can outlive its `db:` metadata key (an interrupted drop), and the
        // engine path has to keep serving those; fall back to a direct handle
        // rather than refusing, which is what this did before.
        let collection = match actual_name.split_once(':') {
            Some((db_name, coll_name)) => self
                .get_database(db_name)
                .and_then(|db| db.system_collection(coll_name))
                .unwrap_or_else(|_| {
                    Collection::open(actual_name.clone(), ks.clone(), self.db.clone())
                }),
            None => Collection::open(actual_name.clone(), ks.clone(), self.db.clone()),
        };

        self.collections
            .insert(name.to_string(), collection.clone());
        if actual_name != name {
            self.collections.insert(actual_name, collection.clone());
        }

        Ok(collection)
    }

    /// Delete a collection
    pub fn delete_collection(&self, name: &str) -> DbResult<()> {
        let linked = super::foreign_keys::before_drop(&self.db, name)?;
        let result = self.delete_collection_unlinked(name);
        if linked {
            super::foreign_keys::bump_epoch();
        }
        result
    }

    fn delete_collection_unlinked(&self, name: &str) -> DbResult<()> {
        if let Some(ks) = super::collection_registry::get(&self.db, name).and_then(|r| r.ks) {
            {
                let _catalog = super::collection_registry::catalog_lock();
                super::collection_registry::drop_shared(&self.db, name, ks)?;
            }
            self.collections.remove(name);
            self.evict_database_cached_collection(name);
            super::collection::index_meta::invalidate_index_meta(&self.db, name);
            return Ok(());
        }
        if self.db.cf_handle(name).is_none() {
            return Err(DbError::CollectionNotFound(name.to_string()));
        }

        // MultiThreaded mode: drop_cf takes &self and synchronizes internally
        super::cf_ops::timed(|| self.db.drop_cf(name))
            .map_err(|e| DbError::InternalError(format!("Failed to delete collection: {}", e)))?;

        if let Err(e) = super::collection_registry::forget(&self.db, name) {
            tracing::warn!("Failed to deregister collection '{}': {}", name, e);
        }

        // Drop the stale cached handle so a later same-name create starts fresh.
        self.collections.remove(name);
        self.evict_database_cached_collection(name);
        super::collection::index_meta::invalidate_index_meta(&self.db, name);

        Ok(())
    }

    /// Evict `db:coll` from the owning `Database`'s handle cache, if that
    /// database is loaded (audit D8: the two caches share instances), and
    /// drop the query results cached against it: called when a collection is
    /// created or deleted, after which no earlier answer about it holds.
    fn evict_database_cached_collection(&self, cf_name: &str) {
        let loaded = cf_name.split_once(':').and_then(|(db_name, coll_name)| {
            self.databases
                .get(db_name)
                .map(|database| (database, coll_name))
        });
        match loaded {
            // Invalidates the query cache too.
            Some((database, coll_name)) => database.evict_cached_collection(coll_name),
            None => super::query_cache::invalidate_collection("", cf_name),
        }
    }

    /// List all collection names
    pub fn list_collections(&self) -> Vec<String> {
        // Shared-layout collections have no column family: the registry is
        // the list.
        if super::collection_registry::available(&self.db) {
            return super::collection_registry::list_all(&self.db)
                .into_iter()
                .filter(|name| {
                    !self.pending_cf_drops.contains(name)
                        || super::collection_registry::is_shared(&self.db, name)
                })
                .collect();
        }
        // Use the live in-memory CF list — DB::list_cf would re-read the
        // MANIFEST from disk on every call
        self.db
            .cf_names()
            .into_iter()
            .filter(|name| name != "default" && name != META_CF)
            .collect()
    }

    /// Every database's collections, grouped, from a single pass over the
    /// column-family list.
    ///
    /// [`Database::list_collections`] scans *all* column families to find the
    /// ones carrying its prefix, so calling it once per database is O(dbs ×
    /// cfs) — and `cf_names()` clones every name on each call. A sweep over 89
    /// databases holding 1718 collections allocated ~153k strings per pass;
    /// this does 1718. Callers that walk the whole instance (the cluster stats
    /// collector, the heartbeat, the status endpoint) should use this instead.
    ///
    /// Column families awaiting a background drop are omitted, matching
    /// [`Database::list_collections`].
    ///
    /// Keys come from the column-family names, *not* from the database
    /// registry: a CF can outlive its `db:` entry when a drop is interrupted.
    /// Callers enumerating databases should drive from [`Self::list_databases`]
    /// and look the group up here.
    pub fn collections_grouped(&self) -> HashMap<String, Vec<String>> {
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();

        // From the `_meta` registry rather than `DB::cf_names()`, which clones
        // every column-family name in the instance and contends with the CF
        // map's write lock (held across each OPTIONS rewrite). Falls back to
        // the column-family map when there is no `_meta` to consult.
        let registered = if super::collection_registry::available(&self.db) {
            super::collection_registry::list_all(&self.db)
        } else {
            self.db
                .cf_names()
                .into_iter()
                .filter(|cf| cf != "default" && cf != META_CF)
                .collect()
        };

        for cf_name in registered {
            if self.pending_cf_drops.contains(&cf_name)
                && !super::collection_registry::is_shared(&self.db, &cf_name)
            {
                continue;
            }
            // Collection CFs are named "<database>:<collection>"; anything
            // without the separator is not one.
            let Some((db_name, coll_name)) = cf_name.split_once(':') else {
                continue;
            };
            grouped
                .entry(db_name.to_string())
                .or_default()
                .push(coll_name.to_string());
        }

        grouped
    }

    /// Per-component memory attribution, for the `/metrics` endpoint.
    ///
    /// Exists because a 613-collection instance was OOM-killed at 21.7 GB RSS
    /// while holding 6.3 GB of data, and the arithmetic that *looks* like it
    /// explains that (613 collections x the 64 MB per-CF write buffer) is not
    /// evidence — several other consumers are unbounded too. These are the
    /// numbers that say which one actually grew.
    ///
    /// Costs one FFI property read per column family per counter, so this is
    /// computed on demand at scrape time and never on a timer.
    /// Cumulative counters of the storage engine (see `Kv::engine_counters`).
    pub fn engine_counters(&self) -> Vec<(&'static str, &'static str, u64)> {
        self.db.engine_counters()
    }

    /// Maximum retained document operations per watched keyspace.
    /// Zero (the default) disables key histories.
    pub fn set_change_history_limit(&self, limit: usize) {
        self.db.set_change_history_limit(limit);
    }

    /// Which storage engine holds this instance's data.
    pub fn engine_kind(&self) -> super::kv::EngineKind {
        self.db.engine_kind()
    }

    pub fn memory_breakdown(&self) -> MemoryBreakdown {
        let mut out = MemoryBreakdown::default();

        let cf_names: Vec<String> = self
            .db
            .cf_names()
            .into_iter()
            .filter(|n| !self.pending_cf_drops.contains(n))
            .collect();
        out.column_families = cf_names.len() as u64;

        let mem = self.db.memory(&cf_names);
        out.memtable_bytes = mem.memtable_bytes;
        out.memtable_total_bytes = mem.memtable_total_bytes;
        out.table_readers_bytes = mem.table_readers_bytes;
        out.sst_files = mem.table_files;
        out.block_cache_bytes = mem.block_cache_bytes;
        out.block_cache_capacity_bytes = profile().block_cache_bytes as u64;
        out.block_cache_pinned_bytes = mem.block_cache_pinned_bytes;

        // The handles live in each `Database`'s own cache, not in the engine's
        // (`self.collections` is the legacy per-engine one and holds almost
        // nothing). Summing the per-database maps is what actually counts the
        // 600-odd live handles, each of which carries a broadcast ring.
        out.cached_collection_handles = self
            .databases
            .iter()
            .map(|entry| entry.value().cached_collection_count() as u64)
            .sum::<u64>()
            + self.collections.len() as u64;

        out
    }

    /// Save a collection - a no-op: every write is persisted
    pub fn save_collection(&self, _name: &str) -> DbResult<()> {
        // The engine persists every write, nothing to do
        Ok(())
    }

    /// Flush all pending writes to disk
    pub fn flush(&self) -> DbResult<()> {
        // `DB::flush` flushes the default column family only. Collection data
        // lives in the shared keyspace (and `_meta` holds the catalog), so
        // flush those explicitly.
        self.db
            .flush()
            .map_err(|e| DbError::InternalError(format!("Failed to flush: {}", e)))?;
        for name in [super::keyspace::SHARED_CF, META_CF] {
            if let Some(cf) = self.db.cf_handle(name) {
                self.db.flush_cf(&cf).map_err(|e| {
                    DbError::InternalError(format!("Failed to flush {}: {}", name, e))
                })?;
            }
        }
        Ok(())
    }

    // ==================== Transaction Operations ====================

    /// Initialize transaction manager (call once on startup if transactions are needed)
    ///
    /// Runs at most once per engine (and its clones): concurrent first
    /// callers block on the cell rather than each replaying the WAL.
    pub fn initialize_transactions(&self) -> DbResult<()> {
        self.transaction_manager
            .get_or_try_init(|| -> DbResult<Arc<TransactionManager>> {
                let wal_path = self.path.join("transaction.wal");

                // Recover any committed transactions from WAL BEFORE creating
                // the manager.
                let recovered = self.recover_transactions()?;

                let manager = TransactionManager::new(wal_path)?;

                // Audit M7: the log holds nothing that is not applied now, so
                // empty it instead of re-reading an ever-growing file at every
                // startup. Kept when recovery skipped something, so it stays
                // available for inspection.
                if recovered {
                    if let Err(e) = manager.checkpoint() {
                        tracing::warn!("Failed to truncate transaction WAL: {}", e);
                    }
                }

                tracing::info!("Transaction manager initialized");
                Ok(Arc::new(manager))
            })
            .map(|_| ())
    }

    /// Get transaction manager (initializes if needed)
    pub fn transaction_manager(&self) -> DbResult<Arc<TransactionManager>> {
        if let Some(manager) = self.transaction_manager.get() {
            return Ok(manager.clone());
        }
        self.initialize_transactions()?;
        self.transaction_manager.get().cloned().ok_or_else(|| {
            DbError::InternalError("Transaction manager not initialized".to_string())
        })
    }

    /// The manager, only if something already initialized it.
    fn initialized_transaction_manager(&self) -> DbResult<Arc<TransactionManager>> {
        self.transaction_manager.get().cloned().ok_or_else(|| {
            DbError::InternalError("Transaction manager not initialized".to_string())
        })
    }

    /// Recover committed transactions from WAL (called on startup).
    ///
    /// Returns whether every committed transaction in the log was applied.
    /// Since operations stopped being logged, a log written by this version
    /// holds none; replay is kept for logs left by older ones.
    fn recover_transactions(&self) -> DbResult<bool> {
        use crate::transaction::wal::WalReader;

        let wal_path = self.path.join("transaction.wal");
        if !wal_path.exists() {
            return Ok(true); // No WAL to recover
        }

        let reader = WalReader::new(&wal_path);
        let committed_txs = reader.replay()?;

        let with_ops: Vec<_> = committed_txs
            .into_iter()
            .filter(|tx| !tx.operations.is_empty())
            .collect();
        if with_ops.is_empty() {
            return Ok(true);
        }

        tracing::info!(
            "Recovering {} committed transactions from WAL",
            with_ops.len()
        );

        let mut complete = true;
        for tx in with_ops {
            // A conflict here most likely means the transaction was already
            // applied before the restart; skip it rather than refuse to start.
            if let Err(e) = self.apply_operations_atomically(tx.operations.clone(), true) {
                tracing::warn!("Skipping transaction {} during WAL recovery: {}", tx.id, e);
                complete = false;
            }
        }

        tracing::info!("Transaction recovery complete");
        Ok(complete)
    }

    /// Stage every operation, across all collections, into ONE `KvBatch`
    /// and write it. All collections are column families of the same RocksDB
    /// instance, so the batch is atomic across them: either every document,
    /// index entry and version record lands, or none does. In-memory effects
    /// (vector indexes, counts, change events) run only after the write.
    fn apply_operations_atomically(
        &self,
        operations: Vec<crate::transaction::Operation>,
        sync: bool,
    ) -> DbResult<()> {
        self.apply_operations_checking_reads(operations, sync, &[], None)
    }

    /// [`Self::apply_operations_atomically`] for a transaction that tracked
    /// what it read (`reads`, per collection): the commit goes through only
    /// if every document it read by key is still at the revision read, and
    /// nothing was committed to a collection it read by range. The checks
    /// and the write are one step as far as other commits are concerned:
    /// the keys read are locked like the keys written, and a collection
    /// read by range is closed to other transactions' commits meanwhile.
    fn apply_operations_checking_reads(
        &self,
        operations: Vec<crate::transaction::Operation>,
        sync: bool,
        reads: &[(String, Arc<super::keyspace::ReadTracker>)],
        term: Option<u64>,
    ) -> DbResult<()> {
        let mut prepared = self.prepare_commit(operations, reads)?;
        prepared.commit_under(&self.db, term)?;
        // A transaction that only read has nothing to write, or to sync.
        if !prepared.staged.is_empty() {
            let mut write_opts = crate::storage::kv::KvWriteOptions::default();
            write_opts.set_sync(sync);
            self.db
                .write_opt(std::mem::take(&mut prepared.batch), &write_opts)
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to commit transaction batch: {}", e))
                })?;
        }
        prepared.finish();
        Ok(())
    }

    /// Lock, check and stage a transaction's operations: everything a
    /// commit does before its write. Nothing is written; dropping the
    /// result releases what it holds.
    fn prepare_commit(
        &self,
        operations: Vec<crate::transaction::Operation>,
        reads: &[(String, Arc<super::keyspace::ReadTracker>)],
    ) -> DbResult<super::group_commit::PreparedCommit> {
        // Whole: a transaction's writes are logged by nobody else.
        super::group_commit::prepare(
            &self.db,
            operations,
            reads,
            &|name| self.system_collection(name),
            true,
        )
    }

    /// Have `observer` told of every write a delete cascades into through a
    /// foreign key, once it is stored (`storage::foreign_keys`). The server
    /// uses it to put those writes in the replication log.
    ///
    /// Its second argument is the commit, when a cluster's writer made it
    /// ([`Self::commit_transaction_under`]).
    pub fn observe_cascades(
        &self,
        observer: impl Fn(Vec<super::foreign_keys::Cascaded>, Option<super::group_commit::Commit>)
            + Send
            + Sync
            + 'static,
    ) {
        super::foreign_keys::observe_cascades(&self.db, Arc::new(observer));
    }

    /// Have `hook` told of every document its collections commit, whatever
    /// the path of the write (card #1215: the server fires triggers from
    /// it). Writes applied from another node are not told.
    pub fn set_change_hook(&self, hook: Arc<dyn super::change_hook::ChangeHook>) {
        super::change_hook::set(&self.db, hook);
    }

    /// The commits a previous run stored and may not have logged. Each is
    /// to be logged, unless it is in the log, then forgotten
    /// ([`Self::forget_unlogged`]).
    pub fn unlogged_commits(&self) -> Vec<super::group_commit::UnloggedCommit> {
        super::group_commit::unlogged_commits(&self.db, &|name| self.get_collection(name))
    }

    /// See [`Self::unlogged_commits`].
    pub fn forget_unlogged(&self, commit: &super::group_commit::Commit) {
        super::group_commit::forget_unlogged(&self.db, commit)
    }

    /// The writes a previous run stored and may not have logged, and the
    /// records to give [`Self::forget_unlogged_writes`] once they are.
    pub fn unlogged_writes(&self) -> (Vec<super::unlogged::UnloggedWrite>, Vec<String>) {
        super::unlogged::unlogged_writes(&self.db)
    }

    /// See [`Self::unlogged_writes`].
    pub fn forget_unlogged_writes(&self, records: Vec<String>) {
        super::unlogged::forget(&self.db, records)
    }

    /// Say when the observer of [`Self::observe_cascades`] wants the writes
    /// of a transaction's commit, which it is told of whole: a commit
    /// copies its documents for it only while `listening` answers yes.
    pub fn observe_commits_when(&self, listening: impl Fn() -> bool + Send + Sync + 'static) {
        super::foreign_keys::listen_when(&self.db, Arc::new(listening));
    }

    /// Have `arbiter` claim every unique value a write takes on this
    /// instance (`storage::unique_arbiter`, card #1075).
    pub fn set_unique_arbiter(&self, arbiter: super::unique_arbiter::Arbiter) {
        super::unique_arbiter::set(&self.db, arbiter);
    }

    /// Say which node of a cluster this instance is: `node` is the id it
    /// was started with (`None` when it was given none), `peers` whether
    /// it replicates with others. Counter fields are numbered by one node,
    /// which they name (`storage::counters`).
    pub fn set_local_node(&self, node: Option<String>, peers: bool) {
        super::counters::set_local(&self.db, super::counters::Local { node, peers });
    }

    /// Whether commits can be handed to the group committer: the engine
    /// must be able to write several commits' batches as one.
    pub fn groups_commits(&self) -> bool {
        #[cfg(feature = "engine-solistore")]
        {
            self.db.engine_kind() == super::kv::EngineKind::Solistore
        }
        #[cfg(not(feature = "engine-solistore"))]
        {
            false
        }
    }

    /// [`Self::commit_transaction`] without a thread waiting for the fsync:
    /// the commit is prepared here, then written by the group committer
    /// with every other commit waiting at that moment, as one batch and one
    /// fsync, and finished there. Only for engines that
    /// [`Self::groups_commits`].
    pub async fn commit_transaction_grouped(
        &self,
        tx_id: crate::transaction::TransactionId,
    ) -> DbResult<()> {
        self.commit_transaction_grouped_under(tx_id, None).await
    }

    /// [`Self::commit_transaction_grouped`], by a cluster's writer under
    /// the term it checked (see [`Self::commit_transaction_under`]).
    pub async fn commit_transaction_grouped_under(
        &self,
        tx_id: crate::transaction::TransactionId,
        term: Option<u64>,
    ) -> DbResult<()> {
        let manager = self.initialized_transaction_manager()?;
        let (operations, sync, reads) = manager.prepare_commit_with_reads(tx_id)?;
        let reads = reads.map(|reads| reads.trackers()).unwrap_or_default();
        let prepared = self
            .prepare_commit(operations, &reads)
            .and_then(|mut prepared| {
                prepared.commit_under(&self.db, term)?;
                Ok(prepared)
            });
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                manager.abort(tx_id);
                return Err(e);
            }
        };
        let written = if prepared.staged.is_empty() {
            prepared.finish();
            Ok(())
        } else {
            let committer = self
                .committer
                .get_or_init(|| super::group_commit::GroupCommitter::start(&self.db));
            committer.commit(prepared, sync).await
        };
        if let Err(e) = written {
            manager.abort(tx_id);
            return Err(e);
        }
        manager.finish_commit(tx_id)
    }

    /// Commit a transaction by applying all operations atomically.
    ///
    /// Audit D2: this used to write one batch per collection and only then
    /// validate, so a failed validation or a failure in a later collection
    /// left earlier writes committed, and the transaction (with its locks)
    /// lingered until the expiry reaper. Now: validate, stage everything into
    /// one batch, write once. Any failure writes nothing, and the transaction
    /// is removed and its locks released before the error is returned.
    pub fn commit_transaction(&self, tx_id: crate::transaction::TransactionId) -> DbResult<()> {
        self.commit_transaction_under(tx_id, None)
    }

    /// [`Self::commit_transaction`], by a cluster's writer under `term`: the
    /// term its lease was checked for, which the observer of the commit is
    /// told. Read again once the write is stored, it could be gone (a
    /// process paused in between), and the commit then went into the log as
    /// one no later writer could set aside.
    pub fn commit_transaction_under(
        &self,
        tx_id: crate::transaction::TransactionId,
        term: Option<u64>,
    ) -> DbResult<()> {
        let manager = self.initialized_transaction_manager()?;

        // Freezes the transaction and validates it; aborts it on failure.
        // `reads`: what its queries read, at the levels that track it.
        let (operations, sync, reads) = manager.prepare_commit_with_reads(tx_id)?;
        let reads = reads.map(|reads| reads.trackers()).unwrap_or_default();

        // Staging re-reads every touched document while this transaction
        // still holds its exclusive locks, so the conflict checks see the
        // state the write will land on.
        if let Err(e) = self.apply_operations_checking_reads(operations, sync, &reads, term) {
            manager.abort(tx_id);
            return Err(e);
        }

        manager.finish_commit(tx_id)
    }

    /// Rollback a transaction (operations already in WAL as aborted)
    pub fn rollback_transaction(&self, tx_id: crate::transaction::TransactionId) -> DbResult<()> {
        let manager = self.initialized_transaction_manager()?;

        // Just mark as aborted - operations were never applied
        manager.rollback(tx_id)?;

        Ok(())
    }
}

/// Where a SoliDB process's engine memory actually is.
///
/// One field per consumer that can grow without a ceiling, so a growth event
/// can be attributed instead of guessed at. See
/// [`StorageEngine::memory_breakdown`].
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct MemoryBreakdown {
    /// Live memtables across every column family.
    pub memtable_bytes: u64,
    /// Live plus immutable memtables; the gap over `memtable_bytes` is flush
    /// backlog. Capped only by `--memtable-budget`, which is unset in prod.
    pub memtable_total_bytes: u64,
    /// Index and filter blocks pinned per open SST, *outside* the block cache
    /// unless `--bounded-index-cache` is set. Never evicted.
    pub table_readers_bytes: u64,
    /// Usage of the single shared block cache.
    pub block_cache_bytes: u64,
    /// Its capacity: `--block-cache`, else sized from the memory in prod
    /// (see [`EngineProfile::prod_sized`]).
    pub block_cache_capacity_bytes: u64,
    /// The part of that cache that cannot be evicted.
    pub block_cache_pinned_bytes: u64,
    /// SST files across all levels of all column families.
    pub sst_files: u64,
    /// Column families, i.e. collections plus `default` and `_meta`.
    pub column_families: u64,
    /// `Collection` handles held in the engine's unbounded cache.
    pub cached_collection_handles: u64,
}

impl Drop for StorageEngine {
    fn drop(&mut self) {
        // Only the last live handle tears down. `StorageEngine` is Clone and
        // this runs for every clone, so without the check a clone going out of
        // scope mid-request would block on the join below.
        let last = Arc::strong_count(&self.liveness) == 1;

        if last {
            // Before the engine is dropped. Never for a clone that goes while
            // others live: they share these handles, and with them the counts
            // and the vector index changes not on disk yet. The server's stop
            // lost both that way (card #1407).
            self.collections.clear();
            self.databases.clear();

            super::foreign_keys::forget_engine(&self.db);
            super::counters::forget_local(&self.db);
            super::collection::core::forget_closing(&self.db);
            // The thread that seals column blocks holds collections of this
            // database while it works: joined before the database closes.
            super::blocks::stop_sealer(&self.db);
            super::columnar::stop_index_builds(&self.db);
            // Before the flush and before this handle's `Arc<DB>` goes away:
            // a background dropper still inside `drop_cf` races the static
            // destructors that free RocksDB's global option-type registry, and
            // the process aborts with SIGSEGV or `std::bad_alloc` *after* all
            // its work reported success. This is what made
            // `rbac_admin_endpoints_tests` fail at process exit with every test
            // green, and it was the same race on the server's shutdown path.
            self.pending_cf_drops.join_droppers();
        }

        // Flush the engine before drop (DB is thread-safe, direct access is safe)
        let _ = self.flush();
    }
}
