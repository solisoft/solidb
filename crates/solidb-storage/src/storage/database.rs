use super::kv::Kv as DB;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use super::collection::Collection;
use super::columnar::*;
use super::pending_drops::{Claim, PendingCfDrops};
use crate::error::{DbError, DbResult};

use serde_json::Value;

/// Represents a database that contains multiple collections
#[derive(Clone)]
pub struct Database {
    /// Database name
    pub name: String,
    /// The engine - thread-safe for reads, internal locking for writes
    db: Arc<DB>,
    /// Lock for column family operations (create/delete)
    cf_lock: Arc<RwLock<()>>,
    /// Cached collection handles (DashMap for lock-free concurrent access)
    collections: Arc<DashMap<String, Collection>>,
    /// Column families scheduled for background drop — treated as deleted
    pending_cf_drops: Arc<PendingCfDrops>,
    /// The owning `StorageEngine`'s handle cache, when there is one. It keys
    /// handles by CF name (and, for `_system`, by bare name too), and they
    /// are the same `Collection` instances as ours — so both caches must be
    /// evicted together or a recreated collection keeps being served its
    /// predecessor's filters, vector index and change channel (audit D8).
    engine_collections: Option<Arc<DashMap<String, Collection>>>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("name", &self.name)
            .finish()
    }
}

impl Database {
    /// A suffix alone is not evidence that the collection belongs to a shard set.
    pub fn is_physical_shard(&self, name: &str) -> bool {
        if !solidb_types::shard::physical_shard_name(name) {
            return false;
        }
        let Some((parent, suffix)) = name.rsplit_once("_s") else {
            return false;
        };
        self.system_collection(parent)
            .ok()
            .and_then(|c| c.get_shard_config())
            .is_some_and(|cfg| suffix.parse::<u16>().is_ok_and(|n| n < cfg.num_shards))
    }

    /// Only newly claimed names are checked. Existing physical shards remain
    /// valid when the replication factor changes or a collection grows.
    pub fn check_new_shard_names(&self, parent: &str, old: u16, count: u16) -> DbResult<()> {
        if count <= old {
            return Ok(());
        }
        let prefix = format!("{parent}_s");
        for name in self.list_collections() {
            if let Some(number) = name.strip_prefix(&prefix) {
                if number
                    .parse::<u16>()
                    .is_ok_and(|n| (old..count).contains(&n) && n.to_string() == number)
                {
                    return Err(DbError::CollectionAlreadyExists(name));
                }
            }
        }
        Ok(())
    }

    /// Serialize the final namespace check and config write with collection creation.
    pub fn configure_shards(
        &self,
        name: &str,
        config: &solidb_types::CollectionShardConfig,
    ) -> DbResult<()> {
        let coll = self.get_collection(name)?;
        coll.ensure_writable_rows()?;
        // A rebalance moves physical shards only. Serialize the initial
        // emptiness check with document commits before publishing routing.
        let _keys = (config.num_shards > 0
            && coll.get_shard_config().is_none_or(|c| c.num_shards == 0))
        .then(|| coll.lock_all_keys());
        let _legacy = (!super::collection_registry::shared_layout_enabled(&self.db))
            .then(|| self.cf_lock.write().unwrap());
        let _catalog = super::collection_registry::catalog_lock();
        if coll.ks.is_dead() {
            return Err(DbError::ConflictError(
                "Collection changed during sharding".into(),
            ));
        }
        let old = coll.get_shard_config().map_or(0, |c| c.num_shards);
        self.check_new_shard_names(name, old, config.num_shards)?;
        if config.num_shards > 1
            && config.num_shards != old
            && coll.get_all_indexes().iter().any(|i| i.unique)
        {
            return Err(DbError::ConflictError(
                "Unique secondary indexes require a single shard".into(),
            ));
        }
        if old == 0
            && config.num_shards > 0
            && (coll.count() != 0 || !coll.scan(Some(1)).is_empty())
        {
            return Err(DbError::ConflictError(
                "Cannot enable sharding on a populated collection. Copy the documents into a new sharded collection.".into()
            ));
        }
        coll.set_shard_config(config)
    }

    /// Create a new database handle
    pub fn new(name: String, db: Arc<DB>, pending_cf_drops: Arc<PendingCfDrops>) -> Self {
        Self {
            name,
            db,
            cf_lock: Arc::new(RwLock::new(())),
            collections: Arc::new(DashMap::new()),
            pending_cf_drops,
            engine_collections: None,
        }
    }

    /// Share the owning engine's handle cache so this database evicts from
    /// it too; see `engine_collections`.
    pub fn with_engine_cache(
        mut self,
        engine_collections: Arc<DashMap<String, Collection>>,
    ) -> Self {
        self.engine_collections = Some(engine_collections);
        self
    }

    /// Forget every cached handle for `collection_name`, here and in the
    /// engine's cache, and every query result cached against it. Called when
    /// the collection is created or deleted: a result computed against a
    /// previous incarnation (a dropped collection or database of the same
    /// name) must not answer for the new one.
    ///
    /// A handle on the collection as it is now stays: another thread opened
    /// it between the creation and this call, and writes through it. A
    /// second handle would have a count of its own.
    pub fn evict_cached_collection(&self, collection_name: &str) {
        super::query_cache::invalidate_collection(&self.name, collection_name);
        let cf_name = self.collection_cf_name(collection_name);
        self.collections.remove_if(collection_name, |_, cached| {
            cached.backing_id().ok().is_none_or(|id| {
                super::collection_registry::get(&self.db, &cf_name).and_then(|r| r.ks) != Some(id)
            })
        });
        if let Some(engine) = &self.engine_collections {
            engine.remove(&self.collection_cf_name(collection_name));
            // `StorageEngine::system_collection` also caches `_system`
            // collections under their unqualified name.
            if self.name == "_system" {
                engine.remove(collection_name);
            }
        }
    }

    // ... existing ...

    /// Create a new collection in this database
    pub fn create_collection(
        &self,
        collection_name: String,
        collection_type: Option<String>,
    ) -> DbResult<()> {
        self.create_collection_inner(collection_name, collection_type, false)
    }

    /// Keep client-created collections out of names reserved by a shard config.
    pub fn create_user_collection(&self, name: String, kind: Option<String>) -> DbResult<()> {
        self.create_collection_inner(name, kind, true)
    }

    fn create_collection_inner(
        &self,
        collection_name: String,
        collection_type: Option<String>,
        user: bool,
    ) -> DbResult<()> {
        let cf_name = self.collection_cf_name(&collection_name);
        // One name, one collection: a query names a columnar collection
        // and a document collection the same way, and reads the columnar
        // one. (A replicated creation is taken as the origin made it.)
        if !super::foreign_keys::is_unchecked() && self.is_columnar_collection(&collection_name) {
            return Err(DbError::CollectionAlreadyExists(collection_name));
        }

        // Default to "document" if not specified
        let type_ = collection_type.unwrap_or_else(|| "document".to_string());

        if super::collection_registry::shared_layout_enabled(&self.db) {
            {
                let _catalog = super::collection_registry::catalog_lock();
                if (user && self.is_physical_shard(&collection_name))
                    || super::collection_registry::get(&self.db, &cf_name).is_some()
                    || (self.db.cf_handle(&cf_name).is_some()
                        && !self.pending_cf_drops.contains(&cf_name))
                {
                    return Err(DbError::CollectionAlreadyExists(collection_name));
                }
                super::collection_registry::create_shared(&self.db, &cf_name, &type_)?;
            }
            self.evict_cached_collection(&collection_name);
            super::collection::index_meta::invalidate_index_meta(&self.db, &cf_name);
            self.create_edge_indexes(&collection_name, &type_);
            return Ok(());
        }

        // Legacy layout: one column family per collection.
        {
            let _cf_guard = self.cf_lock.write().unwrap();
            if user && self.is_physical_shard(&collection_name) {
                return Err(DbError::CollectionAlreadyExists(collection_name));
            }

            // The CF may be a leftover from a dropped database still awaiting
            // its background drop — claim it and recreate fresh instead of
            // failing with "already exists".
            let mut reused = false;
            match self.pending_cf_drops.claim_for_recreate(&cf_name) {
                Claim::Claimed => {
                    // Reuse the doomed CF instead of dropping and recreating
                    // it. Both halves of that pair rewrite the whole OPTIONS
                    // file, so the old path cost ~2× the instance's total CF
                    // count in fsynced I/O to recreate one collection — the
                    // dominant cost of a test suite that drops and recreates
                    // the same names in a loop. Wiping is a range tombstone.
                    if self.db.cf_handle(&cf_name).is_some() {
                        match super::cf_ops::wipe_cf(&self.db, &cf_name) {
                            Ok(()) => {
                                reused = true;
                                super::cf_ops::record_reuse();
                            }
                            Err(e) => {
                                // Fall back to the drop/create pair rather
                                // than hand out a CF that may still hold the
                                // previous incarnation's data.
                                tracing::warn!(
                                    "Reusing column family '{}' failed ({}); dropping it instead",
                                    cf_name,
                                    e
                                );
                                if let Err(e) = super::cf_ops::timed(|| self.db.drop_cf(&cf_name)) {
                                    self.pending_cf_drops.release_claim(&cf_name);
                                    return Err(DbError::InternalError(format!(
                                        "Failed to reclaim pending collection: {}",
                                        e
                                    )));
                                }
                            }
                        }
                    }
                    self.pending_cf_drops.complete(&self.db, &cf_name);
                }
                Claim::InProgress => {
                    // The background dropper is dropping this exact CF right
                    // now — wait for it to finish, then create fresh below.
                    self.pending_cf_drops
                        .wait_until_dropped(&cf_name, Duration::from_secs(30))?;
                }
                Claim::NotPending => {
                    // Check inside lock to avoid TOCTOU race when multiple
                    // threads try to create the same collection concurrently
                    if self.db.cf_handle(&cf_name).is_some() {
                        return Err(DbError::CollectionAlreadyExists(collection_name));
                    }
                }
            }

            if !reused {
                // Use the shared tuned options so collections get LZ4 compression,
                // the shared block cache, and bloom filters (Options::default()
                // would silently skip all of that)
                super::cf_ops::timed(|| self.db.create_cf(&cf_name)).map_err(|e| {
                    DbError::InternalError(format!("Failed to create collection: {}", e))
                })?;
            }
        }
        // A reused CF keeps no state from its previous incarnation, but a
        // cached `Collection` handle would: its counters, filters and vector
        // indexes are all in memory.
        self.evict_cached_collection(&collection_name);
        super::collection::index_meta::invalidate_index_meta(&self.db, &cf_name);

        // Persist collection type (lock-free, thread-safe)
        if let Some(cf) = self.db.cf_handle(&cf_name) {
            self.db
                .put_cf(&cf, "_stats:type".as_bytes(), type_.as_bytes())
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to set collection type: {}", e))
                })?;
        }

        // Register it last: the column family is the underlying truth, so an
        // entry must never outrun the thing it describes. A crash in between
        // leaves an orphan that the startup backfill adopts.
        if super::collection_registry::available(&self.db) {
            if let Err(e) = super::collection_registry::record(&self.db, &cf_name, &type_) {
                tracing::warn!(
                    "Collection '{}' created but not registered ({}); \
                     the next startup will adopt it",
                    cf_name,
                    e
                );
            }
        }

        self.create_edge_indexes(&collection_name, &type_);
        Ok(())
    }

    /// Edge collections are traversed by their _from/_to fields; index those
    /// up-front so graph traversals and GRAPH_RAG never fall back to a full
    /// edge scan. The indexes are non-unique (many edges share a _from/_to)
    /// and creation is idempotent thanks to the pre-probe (skips a field a
    /// user index already covers). The collection is empty here, so the
    /// index backfill is free.
    fn create_edge_indexes(&self, collection_name: &str, type_: &str) {
        if type_ == "edge" {
            if let Ok(coll) = self.get_collection(collection_name) {
                let probe = serde_json::Value::String(String::new());
                for (idx_name, field) in [("_edge_from_idx", "_from"), ("_edge_to_idx", "_to")] {
                    if coll.index_lookup_eq(field, &probe).is_none() {
                        let _ = coll.create_index(
                            idx_name.to_string(),
                            vec![field.to_string()],
                            crate::storage::IndexType::Persistent,
                            false,
                        );
                    }
                }
                // And on both ends, in each order: a traversal reads where
                // an edge leads from these entries, without its document.
                for (idx_name, fields) in [
                    ("_edge_out_idx", ["_from", "_to"]),
                    ("_edge_in_idx", ["_to", "_from"]),
                ] {
                    if !coll.has_pair_index(fields[0], fields[1]) {
                        let _ = coll.create_index(
                            idx_name.to_string(),
                            fields.iter().map(|f| f.to_string()).collect(),
                            crate::storage::IndexType::Persistent,
                            false,
                        );
                    }
                }
            }
        }
    }

    /// Delete a collection from this database
    pub fn delete_collection(&self, collection_name: &str) -> DbResult<()> {
        self.delete_collection_if_current(collection_name, None)
    }

    /// Compare the generation under the catalog lock, including on cleanup
    /// after a failed materialization. A reused name is not the same target.
    pub fn delete_collection_if_current(
        &self,
        collection_name: &str,
        expected: Option<u64>,
    ) -> DbResult<()> {
        self.drop_checked(collection_name, expected, None)
    }

    /// Recheck both generations and the active reservation under the catalog
    /// lock. Never follow a stale name to a replacement or view backing.
    pub fn delete_physical_shard(&self, name: &str, parent: &Collection) -> DbResult<()> {
        let shard = self.system_collection(name)?;
        shard.ensure_writable_rows()?;
        self.drop_checked(name, None, Some((parent, &shard)))
    }

    fn drop_checked(
        &self,
        collection_name: &str,
        expected: Option<u64>,
        shard: Option<(&Collection, &Collection)>,
    ) -> DbResult<()> {
        let cf_name = self.collection_cf_name(collection_name);

        // A collection other collections refer to stays; one that takes
        // part in a foreign key takes its constraints with it.
        let linked = super::foreign_keys::before_drop(&self.db, &cf_name)?;
        let result = self.delete_collection_unlinked(collection_name, expected, shard);
        if linked {
            super::foreign_keys::bump_epoch();
        }
        result
    }

    fn delete_collection_unlinked(
        &self,
        collection_name: &str,
        expected: Option<u64>,
        shard: Option<(&Collection, &Collection)>,
    ) -> DbResult<()> {
        let cf_name = self.collection_cf_name(collection_name);

        // Shared layout: the record and a range delete, nothing else.
        let catalog = super::collection_registry::catalog_lock();
        let current = super::collection_registry::get(&self.db, &cf_name).and_then(|r| r.ks);
        if let Some((parent, child)) = shard {
            let (logical, _) = collection_name
                .rsplit_once("_s")
                .ok_or_else(|| DbError::BadRequest("Invalid shard name".into()))?;
            let parent_id =
                super::collection_registry::get(&self.db, &self.collection_cf_name(logical))
                    .and_then(|r| r.ks);
            if !self.is_physical_shard(collection_name)
                || current != child.backing_id().ok()
                || parent_id != parent.backing_id().ok()
            {
                return Err(DbError::ConflictError("Shard ownership changed".into()));
            }
        }
        if expected.is_some() && current != expected {
            return Err(DbError::ConflictError(
                "View backing collection has changed".into(),
            ));
        }
        if let Some(ks) = current {
            if let Some(id) = expected {
                let views = self.system_collection("_views")?;
                super::collection_registry::drop_shared_with(&self.db, &cf_name, ks, |batch| {
                    views.unpublish_view(collection_name, id, batch)
                })?;
            } else {
                super::collection_registry::drop_shared(&self.db, &cf_name, ks)?;
            }
            drop(catalog);
            self.evict_cached_collection(collection_name);
            super::collection::index_meta::invalidate_index_meta(&self.db, &cf_name);
            return Ok(());
        }

        drop(catalog);
        // Already scheduled for background drop — logically gone
        if self.pending_cf_drops.contains(&cf_name) {
            return Err(DbError::CollectionNotFound(collection_name.to_string()));
        }

        // Check if collection exists (lock-free read)
        if self.db.cf_handle(&cf_name).is_none() {
            return Err(DbError::CollectionNotFound(collection_name.to_string()));
        }

        // Erase the data now, so the space is reclaimed at deletion time and
        // not whenever the column family is finally dropped. A range
        // tombstone costs a pair of seeks; `drop_cf` rewrites and fsyncs the
        // entire OPTIONS file, which is proportional to the instance's total
        // CF count.
        if let Err(e) = super::cf_ops::wipe_cf(&self.db, &cf_name) {
            tracing::warn!(
                "Wiping column family '{}' before its drop failed: {}",
                cf_name,
                e
            );
        }

        // Then schedule the drop rather than performing it. The marker makes
        // the collection invisible at once — every lookup path filters on
        // `pending_cf_drops.contains` — and leaves the empty shell for a
        // same-name recreate to claim, which is the common case on a test
        // instance. The reaper drops it if nobody comes back.
        if let Err(e) = self.pending_cf_drops.schedule_one(&self.db, &cf_name) {
            // No `_meta` to persist the marker in — a `Database` built over a
            // bare engine handle rather than by `StorageEngine`. Deferring
            // without a durable marker would orphan the column family on a
            // crash, with nothing to resume it, so drop it here instead and
            // pay the OPTIONS rewrite.
            tracing::debug!(
                "Cannot defer the drop of '{}' ({}); dropping it synchronously",
                cf_name,
                e
            );
            super::cf_ops::timed(|| self.db.drop_cf(&cf_name)).map_err(|e| {
                DbError::InternalError(format!("Failed to delete collection: {}", e))
            })?;
        }

        if super::collection_registry::available(&self.db) {
            if let Err(e) = super::collection_registry::forget(&self.db, &cf_name) {
                tracing::warn!("Failed to deregister collection '{}': {}", cf_name, e);
            }
        }

        // Remove from cache — ours and the engine's
        self.evict_cached_collection(collection_name);
        super::collection::index_meta::invalidate_index_meta(&self.db, &cf_name);

        Ok(())
    }

    /// How many `Collection` handles this database is holding open.
    ///
    /// The cache is unbounded and never evicts, and every handle carries a
    /// `tokio::sync::broadcast` ring, so on an instance with hundreds of
    /// collections this is a memory figure, not just a statistic. Reported by
    /// `/metrics` as `solidb_cached_collection_handles`.
    pub fn cached_collection_count(&self) -> usize {
        self.collections.len()
    }

    /// List all collections in this database
    pub fn list_collections(&self) -> Vec<String> {
        // From the `_meta` registry, not `DB::cf_names()`: that clones every
        // column-family name in the whole instance and takes the CF-map read
        // lock, which `create_cf`/`drop_cf` hold for their entire OPTIONS
        // rewrite — so listing one database's collections could block
        // behind a collection being created in another.
        let prefix = format!("{}:", self.name);

        // With no `_meta` to hold entries — a `Database` built over a bare
        // engine handle rather than by `StorageEngine` — fall back to the
        // column-family map, which is the underlying truth either way. The
        // registry is an optimisation; it must never be a way for a
        // collection to disappear.
        let names = if super::collection_registry::available(&self.db) {
            super::collection_registry::list(&self.db, &self.name)
        } else {
            self.db
                .cf_names()
                .into_iter()
                .filter_map(|cf| cf.strip_prefix(&prefix).map(|n| n.to_string()))
                .collect()
        };

        names
            .into_iter()
            // Skip collections awaiting their background drop — logically
            // deleted, and their entry is already gone in the common path.
            .filter(|name| {
                let full = format!("{}{}", prefix, name);
                !self.pending_cf_drops.contains(&full)
                    || super::collection_registry::is_shared(&self.db, &full)
            })
            .collect()
    }

    /// Get a collection handle by a name that came from a caller — an HTTP
    /// path segment, SDBQL query text, or a driver command.
    ///
    /// Refuses the credential collections (`_env`, `_admins`, `_api_keys`):
    /// they are ordinary column families, so every generic read path reached
    /// them with only `Read` permission (SEC-176). Server-side code that owns
    /// these collections calls [`Self::system_collection`] instead.
    pub fn get_collection(&self, collection_name: &str) -> DbResult<Collection> {
        if crate::storage::is_protected_collection(collection_name) {
            return Err(crate::storage::protected_collection_error(collection_name));
        }
        self.system_collection(collection_name)
    }

    /// Local committed document revision. Never open a Collection here:
    /// a cold handle can rebuild a missing count by walking the documents.
    pub fn collection_revision(&self, name: &str, bypass_row_policy: bool) -> DbResult<String> {
        let id = self.revision_keyspace(name)?;
        self.db.with_revision(id, |token| {
            self.check_revision_read(name, id, bypass_row_policy)?;
            Ok(token)
        })
    }

    /// Net key changes at the same local publication boundary as the token.
    pub fn collection_changes(
        &self,
        name: &str,
        since: &str,
        bypass_row_policy: bool,
    ) -> DbResult<super::kv::CollectionChanges> {
        let id = self.revision_keyspace(name)?;
        self.db
            .collection_changes(id, since, || {
                self.check_revision_read(name, id, bypass_row_policy)
            })?
            .ok_or_else(|| {
                DbError::OperationNotSupported(
                    "COLLECTION_CHANGES requires --change-history N".into(),
                )
            })
    }

    fn revision_keyspace(&self, name: &str) -> DbResult<u64> {
        if crate::storage::is_protected_collection(name) || name.contains(':') {
            return Err(crate::storage::protected_collection_error(name));
        }
        let full = self.collection_cf_name(name);
        let record = super::collection_registry::get(&self.db, &full)
            .ok_or_else(|| DbError::CollectionNotFound(name.into()))?;
        record
            .ks
            .filter(|_| matches!(record.type_.as_str(), "document" | "edge"))
            .ok_or_else(|| {
                DbError::OperationNotSupported(
                    "COLLECTION_REVISION requires a shared document or edge collection".into(),
                )
            })
    }

    fn check_revision_read(&self, name: &str, id: u64, bypass_row_policy: bool) -> DbResult<()> {
        use super::collection::{ROW_POLICY_META_KEY, SHARD_CONFIG_KEY};
        use super::keyspace::{KsPrefix, SHARED_CF};
        // A drop/recreate may have raced the first catalog lookup.
        if self.revision_keyspace(name)? != id {
            return Err(DbError::CollectionNotFound(name.into()));
        }
        let cf = self
            .db
            .cf_handle(SHARED_CF)
            .ok_or_else(|| DbError::CollectionNotFound(name.into()))?;
        let present = |key: &str| -> DbResult<bool> {
            Ok(self
                .db
                .get_cf(&cf, KsPrefix::shared(id).key(key.as_bytes()))?
                .is_some())
        };
        if !bypass_row_policy && present(ROW_POLICY_META_KEY)? {
            return Err(DbError::Forbidden(
                "A row policy restricts this collection".into(),
            ));
        }
        if present(SHARD_CONFIG_KEY)? {
            return Err(DbError::OperationNotSupported(
                "COLLECTION_REVISION cannot cover multiple shards".into(),
            ));
        }
        Ok(())
    }

    /// Get a collection handle for a *write* driven by a caller-supplied name.
    ///
    /// Applies the read guard plus the write-only tier: `_scripts`,
    /// `_services`, `_triggers`, `_jobs`, `_views`, `_graphs`, `_config` stay
    /// listable and queryable, but writing them through the generic document
    /// API bypassed the Admin gate on their dedicated endpoints — inserting a
    /// `_scripts` row plus a `_services` row installs Lua that
    /// `/api/{db}/{service}/{path}` then executes, and a `_triggers` or
    /// `_jobs` row schedules work that runs as `_system`.
    ///
    /// `actor` says who is writing: `_jobs` is admitted for admins and the
    /// server itself, closed to everyone else (see
    /// [`crate::storage::ADMIN_WRITE_COLLECTIONS`]).
    pub fn get_collection_for_write(
        &self,
        collection_name: &str,
        actor: crate::storage::WriteActor,
    ) -> DbResult<Collection> {
        crate::storage::check_write_access(collection_name, actor)?;
        let collection = self.system_collection(collection_name)?;
        collection.ensure_writable_rows()?;
        Ok(collection)
    }

    /// [`Self::get_or_create_collection`] with the write-tier guard, for write
    /// paths that auto-create their target collection.
    pub fn get_or_create_collection_for_write(
        &self,
        collection_name: &str,
        actor: crate::storage::WriteActor,
    ) -> DbResult<Collection> {
        crate::storage::check_write_access(collection_name, actor)?;
        let collection = self.get_or_create_system_collection(collection_name)?;
        collection.ensure_writable_rows()?;
        Ok(collection)
    }

    /// Unrestricted collection lookup, for server-side code that legitimately
    /// owns a credential collection (`AuthService`, the env endpoints, the
    /// Lua `solidb.env` binding).
    ///
    /// Never pass a caller-supplied name to this — that is what
    /// [`Self::get_collection`] is for.
    pub fn system_collection(&self, collection_name: &str) -> DbResult<Collection> {
        // Check cache first (DashMap allows concurrent read without locking)
        if let Some(collection) = self.collections.get(collection_name) {
            return Ok(collection.clone());
        }

        let cf_name = self.collection_cf_name(collection_name);

        // Registry first: a shared record wins over a same-name legacy column
        // family still awaiting its background drop, which reads as deleted.
        let pending = &self.pending_cf_drops;
        let keyspace = || {
            super::collection_registry::keyspace_of(&self.db, &cf_name, |cf| pending.contains(cf))
        };
        loop {
            let Some(ks) = keyspace() else {
                return Err(DbError::CollectionNotFound(collection_name.to_string()));
            };
            let id = ks.id().clone();
            let opened = Collection::open(cf_name.clone(), ks, self.db.clone());
            // One handle per collection: the count lives in it, and what is
            // written through a second one is never counted. The first
            // thread to get here caches its own, the others take that one.
            let entry = self.collections.entry(collection_name.to_string());
            if let Entry::Occupied(cached) = &entry {
                if *cached.get().ks.id() == id {
                    return Ok(cached.get().clone());
                }
            }
            // Dropped, or dropped and created again, since it was looked up:
            // the drop has emptied the cache already, and would not remove
            // this handle.
            if keyspace().is_none_or(|now| *now.id() != id) {
                drop(entry);
                continue;
            }
            return Ok(entry.insert(opened).clone());
        }
    }

    /// Get a collection handle, creating it if it doesn't exist
    pub fn get_or_create_collection(&self, collection_name: &str) -> DbResult<Collection> {
        if crate::storage::is_protected_collection(collection_name) {
            return Err(crate::storage::protected_collection_error(collection_name));
        }
        self.get_or_create_system_collection(collection_name)
    }

    /// [`Self::get_or_create_collection`] without the credential-collection
    /// guard. Same contract as [`Self::system_collection`]: server-side
    /// callers only, never a caller-supplied name.
    pub fn get_or_create_system_collection(&self, collection_name: &str) -> DbResult<Collection> {
        match self.system_collection(collection_name) {
            Ok(collection) => Ok(collection),
            Err(DbError::CollectionNotFound(_)) => {
                self.create_collection(collection_name.to_string(), None)?;
                self.system_collection(collection_name)
            }
            Err(e) => Err(e),
        }
    }

    /// Generate column family name for a collection
    fn collection_cf_name(&self, collection_name: &str) -> String {
        format!("{}:{}", self.name, collection_name)
    }

    /// Get the underlying engine Arc for advanced operations
    pub fn db_arc(&self) -> Arc<DB> {
        self.db.clone()
    }

    // ==================== Columnar Storage Methods ====================

    pub fn create_columnar(&self, name: String, columns: Vec<Value>) -> DbResult<()> {
        let cols: Vec<ColumnDef> = columns
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::BadRequest(format!("Invalid column definition: {}", e)))?;

        // The columns live in a collection of their own, which the HTTP
        // handler creates first; without it `new` finds no keyspace.
        self.create_collection(format!("_columnar_{}", name), None)?;
        ColumnarCollection::new(
            name,
            &self.name,
            self.db.clone(),
            cols,
            CompressionType::Lz4,
        )?;
        Ok(())
    }

    pub fn get_columnar(&self, name: &str) -> DbResult<ColumnarCollectionMeta> {
        let coll = ColumnarCollection::load(name.to_string(), &self.name, self.db.clone())?;
        coll.metadata()
    }

    pub fn delete_columnar(&self, name: &str) -> DbResult<()> {
        // The backing collection, as the HTTP API drops it: `drop` on the
        // columnar handle left this database's cached handle behind.
        self.delete_collection(&format!("_columnar_{}", name))
    }

    pub fn insert_columnar(&self, name: &str, rows: Vec<Value>) -> DbResult<usize> {
        let coll = ColumnarCollection::load(name.to_string(), &self.name, self.db.clone())?;
        let ids = coll.insert_rows(rows)?;
        Ok(ids.len())
    }

    pub fn aggregate_columnar(
        &self,
        name: &str,
        aggregations: Vec<Value>,
        group_by: Option<Vec<String>>,
        filter: Option<String>,
    ) -> DbResult<Vec<Value>> {
        let coll = ColumnarCollection::load(name.to_string(), &self.name, self.db.clone())?;
        let filter = parse_columnar_filter(filter)?;

        // Each entry is `{"column": c, "op": "SUM"|...}`. A malformed entry is
        // an error: skipping it used to return a result that silently lacked
        // the aggregation the caller asked for.
        let mut specs = Vec::with_capacity(aggregations.len());
        for agg in &aggregations {
            let obj = agg.as_object().ok_or_else(|| {
                DbError::BadRequest("each aggregation must be an object".to_string())
            })?;
            let (Some(col), Some(op_str)) = (
                obj.get("column").and_then(|v| v.as_str()),
                obj.get("op").and_then(|v| v.as_str()),
            ) else {
                return Err(DbError::BadRequest(
                    "each aggregation needs string 'column' and 'op'".to_string(),
                ));
            };
            let op = AggregateOp::from_str(op_str).ok_or_else(|| {
                DbError::BadRequest(format!(
                    "unknown aggregate operation '{}': SUM, AVG, COUNT, MIN, MAX and \
                     COUNT_DISTINCT are taken here; STDDEV, VARIANCE, MEDIAN, PERCENTILE and \
                     APPROX_COUNT_DISTINCT are aggregates of a query (COLLECT ... AGGREGATE)",
                    op_str
                ))
            })?;
            specs.push((col.to_string(), op_str.to_lowercase(), op));
        }

        if let Some(groups) = group_by {
            let group_cols: Vec<GroupByColumn> =
                groups.into_iter().map(GroupByColumn::Simple).collect();
            // A grouped result is one row per group carrying a single `_agg`.
            let [(col, _, op)] = specs.as_slice() else {
                return Err(DbError::OperationNotSupported(
                    "grouped aggregation takes exactly one aggregation".to_string(),
                ));
            };
            return match &filter {
                Some(f) => coll.group_by_where(f, &group_cols, col, *op),
                None => coll.group_by(&group_cols, col, *op),
            };
        }

        let mut result = serde_json::Map::new();
        for (col, op_str, op) in specs {
            let val = match &filter {
                Some(f) => coll.aggregate_where(f, &col, op)?,
                None => coll.aggregate(&col, op)?,
            };
            result.insert(format!("{}_{}", col, op_str), val);
        }
        Ok(vec![Value::Object(result)])
    }

    pub fn query_columnar(
        &self,
        name: &str,
        columns: Option<Vec<String>>,
        filter: Option<String>,
        order_by: Option<String>,
        limit: Option<usize>,
    ) -> DbResult<Vec<Value>> {
        let filter = parse_columnar_filter(filter)?;
        // The driver's 0 means no limit.
        self.query_columnar_rows(name, columns, filter, order_by, 0, limit.filter(|l| *l > 0))
    }

    /// The rows of a columnar collection `filter` keeps, projected on
    /// `columns` (all of them when `None`), ordered, then `limit` of them
    /// from the `offset`-th. One request shape for HTTP and the driver.
    pub fn query_columnar_rows(
        &self,
        name: &str,
        columns: Option<Vec<String>>,
        filter: Option<ColumnFilter>,
        order_by: Option<String>,
        offset: usize,
        limit: Option<usize>,
    ) -> DbResult<Vec<Value>> {
        let coll = ColumnarCollection::load(name.to_string(), &self.name, self.db.clone())?;

        let cols_to_read = if let Some(cols) = columns {
            cols
        } else {
            let meta = coll.metadata()?;
            meta.columns.into_iter().map(|c| c.name).collect()
        };
        let cols_refs: Vec<&str> = cols_to_read.iter().map(|s| s.as_str()).collect();

        let mut results = match &filter {
            Some(f) => coll.scan_filtered(f, &cols_refs)?,
            None => coll.read_columns(&cols_refs, None)?,
        };

        // `order_by` is "column" or "column ASC|DESC". The column must be one
        // of the returned ones: it is sorted on the projected rows.
        if let Some(order) = order_by.as_deref().map(str::trim).filter(|o| !o.is_empty()) {
            let mut parts = order.split_whitespace();
            let column = parts.next().unwrap_or_default();
            let desc = match parts.next().map(str::to_uppercase).as_deref() {
                None | Some("ASC") => false,
                Some("DESC") => true,
                Some(_) => {
                    return Err(DbError::BadRequest(
                        "order_by direction must be ASC or DESC".to_string(),
                    ))
                }
            };
            if parts.next().is_some() || !cols_to_read.iter().any(|c| c == column) {
                return Err(DbError::BadRequest(
                    "order_by must be '<column> [ASC|DESC]' on a returned column".to_string(),
                ));
            }
            results.sort_by(|a, b| {
                let ord = compare_json(a.get(column), b.get(column));
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            });
        }

        if offset > 0 {
            results.drain(..offset.min(results.len()));
        }
        if let Some(limit) = limit {
            results.truncate(limit);
        }

        Ok(results)
    }

    pub fn create_columnar_index(&self, collection: &str, column: &str) -> DbResult<()> {
        let coll = ColumnarCollection::load(collection.to_string(), &self.name, self.db.clone())?;
        coll.create_index(column, ColumnarIndexType::Sorted) // Default to sorted
    }

    pub fn list_columnar_indexes(&self, collection: &str) -> DbResult<Vec<ColumnarIndexMeta>> {
        let coll = ColumnarCollection::load(collection.to_string(), &self.name, self.db.clone())?;
        coll.list_indexes()
    }

    pub fn delete_columnar_index(&self, collection: &str, column: &str) -> DbResult<()> {
        let coll = ColumnarCollection::load(collection.to_string(), &self.name, self.db.clone())?;
        coll.drop_index(column)
    }

    /// Generate column family name for a columnar collection
    fn columnar_cf_name(&self, collection_name: &str) -> String {
        format!("{}:_columnar_{}", self.name, collection_name)
    }

    /// Check if a collection is a columnar collection
    /// The row policy declared on the columnar collection `name`: kept on
    /// the collection that backs it, as a document collection keeps its
    /// own.
    pub fn columnar_row_policy(&self, name: &str) -> Option<String> {
        self.get_collection(&format!("_columnar_{}", name))
            .ok()?
            .get_row_policy()
    }

    /// Refuse a read of the columnar collection `name` that cannot apply
    /// its row policy (the HTTP and driver `query` and `aggregate`, which
    /// take one comparison and no expression) to a caller the policy
    /// binds: everyone but an admin.
    pub fn columnar_policy_lets(&self, name: &str, admin: bool) -> DbResult<()> {
        if !admin && self.columnar_row_policy(name).is_some() {
            return Err(DbError::Forbidden(format!(
                "a row policy is declared on the columnar collection '{}': read it with a \
                 query, which applies it",
                name
            )));
        }
        Ok(())
    }

    pub fn is_columnar_collection(&self, collection_name: &str) -> bool {
        let cf_name = self.columnar_cf_name(collection_name);
        let pending = &self.pending_cf_drops;
        super::collection_registry::keyspace_of(&self.db, &cf_name, |cf| pending.contains(cf))
            .is_some()
    }

    /// Get the database name
    pub fn db_name(&self) -> &str {
        &self.name
    }
}

/// Parse the driver's columnar filter string (JSON; see
/// [`crate::storage::columnar::ColumnFilter::from_json`]). Blank means none.
fn parse_columnar_filter(
    filter: Option<String>,
) -> DbResult<Option<crate::storage::columnar::ColumnFilter>> {
    let Some(text) = filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) else {
        return Ok(None);
    };
    let json: Value = serde_json::from_str(text)
        .map_err(|e| DbError::BadRequest(format!("filter is not valid JSON: {}", e)))?;
    crate::storage::columnar::ColumnFilter::from_json(&json).map(Some)
}

/// Total order over JSON scalars for `order_by`: null < bool < number <
/// string; anything else compares equal.
fn compare_json(a: Option<&Value>, b: Option<&Value>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn rank(v: Option<&Value>) -> u8 {
        match v {
            None | Some(Value::Null) => 0,
            Some(Value::Bool(_)) => 1,
            Some(Value::Number(_)) => 2,
            Some(Value::String(_)) => 3,
            _ => 4,
        }
    }
    match (a, b) {
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x.cmp(y),
        (Some(Value::Number(x)), Some(Value::Number(y))) => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(Ordering::Equal),
        (Some(Value::String(x)), Some(Value::String(y))) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_db() -> (Arc<DB>, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db = crate::storage::kv::open(temp_dir.path(), &[]).unwrap();
        (Arc::new(db), temp_dir)
    }

    #[test]
    fn test_create_collection() {
        let (db, _dir) = create_test_db();
        let database = Database::new("testdb".to_string(), db, PendingCfDrops::new());

        assert!(database
            .create_collection("users".to_string(), None)
            .is_ok());
        assert!(database.list_collections().contains(&"users".to_string()));
    }

    #[test]
    fn test_create_duplicate_collection() {
        let (db, _dir) = create_test_db();
        let database = Database::new("testdb".to_string(), db, PendingCfDrops::new());

        database
            .create_collection("users".to_string(), None)
            .unwrap();
        assert!(database
            .create_collection("users".to_string(), None)
            .is_err());
    }

    #[test]
    fn test_delete_collection() {
        let (db, _dir) = create_test_db();
        let database = Database::new("testdb".to_string(), db, PendingCfDrops::new());

        database
            .create_collection("users".to_string(), None)
            .unwrap();
        assert!(database.delete_collection("users").is_ok());
        assert!(!database.list_collections().contains(&"users".to_string()));
    }

    #[test]
    fn test_list_collections() {
        let (db, _dir) = create_test_db();
        let database = Database::new("testdb".to_string(), db, PendingCfDrops::new());

        database
            .create_collection("users".to_string(), None)
            .unwrap();
        database
            .create_collection("products".to_string(), None)
            .unwrap();

        let collections = database.list_collections();
        assert_eq!(collections.len(), 2);
        assert!(collections.contains(&"users".to_string()));
        assert!(collections.contains(&"products".to_string()));
    }
}
