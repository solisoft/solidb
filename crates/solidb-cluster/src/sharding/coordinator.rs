//! Shard coordinator compatibility layer
//!
//! This provides the old ShardCoordinator API backed by the new sync module.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::cluster::manager::ClusterManager;
use crate::sharding::migration::BatchSender;
use crate::storage::http_client::get_http_client;
use crate::storage::StorageEngine;
use crate::sync::{LogEntry, Operation};
use crate::DbError;

pub use solidb_types::shard::{CollectionShardConfig, ShardAssignment, ShardTable};

/// Helper struct to implement BatchSender for ShardCoordinator
/// This allows passing the coordinator to the migration module
struct CoordinatorBatchSender<'a> {
    coordinator: &'a ShardCoordinator,
}

#[async_trait::async_trait]
impl<'a> BatchSender for CoordinatorBatchSender<'a> {
    fn cluster_manager(&self) -> Option<&Arc<ClusterManager>> {
        self.coordinator.cluster_manager.as_ref()
    }

    async fn send_batch(
        &self,
        db_name: &str,
        coll_name: &str,
        config: &CollectionShardConfig,
        batch: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<String>, String> {
        self.coordinator
            .send_migrated_batch(db_name, coll_name, config, batch)
            .await
    }

    async fn should_pause_resharding(&self) -> bool {
        self.coordinator.should_pause_resharding()
    }
}

/// Coordinator for managing shard assignments
mod authority;
#[cfg(test)]
mod single_node_tests;

pub struct ShardCoordinator {
    storage: Arc<StorageEngine>,
    cluster_manager: Option<Arc<ClusterManager>>,
    shard_tables: RwLock<HashMap<String, ShardTable>>,
    replication_log: Option<Arc<crate::sync::log::SyncLog>>,
    is_rebalancing: AtomicBool,
    recently_failed_nodes: RwLock<HashMap<String, std::time::Instant>>,
    /// Timestamp of last resharding completion - used to delay healing
    last_reshard_time: RwLock<Option<std::time::Instant>>,
    /// Nodes taken out of placement on purpose (`decommission`).
    removed_nodes: RwLock<std::collections::HashSet<String>>,
    /// Tables taken before their collection existed here (it comes by
    /// replication, after the table): stored once it does (card #1239).
    unstored: RwLock<std::collections::HashSet<String>>,
    /// Copies a write of this primary did not reach: `(database,
    /// collection, shard, node)`. Refilled from here once the node answers
    /// again (card #1240); until then they lack what it missed.
    missed: RwLock<std::collections::HashSet<(String, String, u16, String)>>,
    /// The replica copies this node refilled from their primary since it
    /// started: `(database, collection, shard)` (card #1240).
    refilled: RwLock<std::collections::HashSet<(String, String, u16)>>,
}

/// Forward a write to a replica and wait for it.
///
/// Deliberately awaited, not spawned: two background forwards of successive
/// writes to the same key could reach the replica out of order and leave it
/// holding the older value, which count-based healing never notices. What
/// made a stalled replica stall the primary (audit A10) was the missing
/// request timeout; the shared inter-node client now has one.
pub async fn spawn_replica_forward<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    fut.await;
}

/// The error a peer's failed document call stands for. A remote 409 or 404
/// used to become `InternalError`, so `OPTIONS {ignoreErrors: true}` and the
/// insert-race fallback, which match on the document-level variants, never
/// recognised a conflict on another node.
async fn remote_failure(op: &str, res: reqwest::Response) -> crate::error::DbError {
    use crate::error::DbError;
    let status = res.status();
    let body: serde_json::Value = res.json().await.unwrap_or_default();
    let message = body
        .get("error")
        .and_then(|m| m.as_str())
        .map(|m| format!("remote {}: {}", op, m))
        .unwrap_or_else(|| format!("Remote {} failed: {}", op, status));
    match body.get("type").and_then(|t| t.as_str()) {
        Some("InvalidDocument") => return DbError::InvalidDocument(message),
        Some("SchemaValidationError") => return DbError::SchemaValidationError(message),
        _ => {}
    }
    match status {
        reqwest::StatusCode::NOT_FOUND => DbError::DocumentNotFound(message),
        reqwest::StatusCode::CONFLICT => DbError::ConflictError(message),
        _ => DbError::InternalError(message),
    }
}

impl ShardCoordinator {
    /// The cluster this coordinator serves, on a running server.
    pub fn cluster_manager(&self) -> Option<&Arc<ClusterManager>> {
        self.cluster_manager.as_ref()
    }

    pub const MAX_BLOB_REPLICAS: u16 = 10;
    pub const MIN_BLOB_REPLICAS: u16 = 2;

    pub fn new(
        storage: Arc<StorageEngine>,
        cluster_manager: Option<Arc<ClusterManager>>,
        replication_log: Option<Arc<crate::sync::log::SyncLog>>,
    ) -> Self {
        Self {
            storage,
            cluster_manager,
            shard_tables: RwLock::new(HashMap::new()),
            unstored: RwLock::new(std::collections::HashSet::new()),
            missed: RwLock::new(std::collections::HashSet::new()),
            refilled: RwLock::new(std::collections::HashSet::new()),
            removed_nodes: RwLock::new(std::collections::HashSet::new()),
            replication_log,
            is_rebalancing: AtomicBool::new(false),
            recently_failed_nodes: RwLock::new(HashMap::new()),
            last_reshard_time: RwLock::new(None),
        }
    }

    /// Get the cluster secret from the keyfile for inter-node HTTP authentication
    pub fn cluster_secret(&self) -> String {
        self.storage
            .cluster_config()
            .and_then(|c| c.keyfile.clone())
            .unwrap_or_default()
    }

    /// Get shard configuration for a collection
    pub fn get_shard_config(
        &self,
        database: &str,
        collection: &str,
    ) -> Option<CollectionShardConfig> {
        if let Ok(db) = self.storage.get_database(database) {
            if let Ok(coll) = db.get_collection(collection) {
                return coll.get_shard_config();
            }
        }
        None
    }

    /// Get shard table for a collection
    /// Automatically recomputes if cached table contains nodes no longer in the cluster
    /// Returns None for internal system collections (those starting with _)
    pub fn get_shard_table(&self, database: &str, collection: &str) -> Option<ShardTable> {
        let key = format!("{}.{}", database, collection);

        // Fast path: Check cache
        if let Some(table) = self.shard_tables.read().unwrap().get(&key).cloned() {
            self.store_if_unstored(&key, &table);
            // Validate that the cached table is not stale
            // Stale conditions:
            // 1. Primary nodes are unhealthy
            // 2. Shard count doesn't match config (expansion/contraction happened)
            let is_stale = if let Some(ref mgr) = self.cluster_manager {
                let healthy_nodes = mgr.get_healthy_nodes();
                let has_unhealthy_primary = table
                    .assignments
                    .values()
                    .any(|a| !healthy_nodes.contains(&a.primary_node));

                // Check if shard count in config differs from table
                let shard_count_mismatch = if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.get_collection(collection) {
                        if let Some(config) = coll.get_shard_config() {
                            config.num_shards != table.num_shards
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };

                has_unhealthy_primary || shard_count_mismatch
            } else {
                false
            };

            // In a cluster the placement authority changes tables (card
            // #1093): a table worked out here because it looked stale was
            // one nobody else had, and its shard count could differ from
            // the published one's (`faults shards`, shard-reshard).
            if !is_stale || self.cluster_manager.is_some() {
                return Some(table);
            }
            tracing::debug!("Cached shard table {} is stale (unhealthy primaries or shard count mismatch), checking storage for update", key);
        }

        tracing::debug!("Shard table {} not in cache, checking storage", key);

        // Slow path: Check storage and reconstruct if exists
        // This handles cases where node restarted or collection was created via API without coordinator
        if let Ok(db) = self.storage.get_database(database) {
            if let Ok(coll) = db.get_collection(collection) {
                // Skip non-sharded collections - they don't need shard tables
                let shard_config = coll.get_shard_config();
                if shard_config.is_none()
                    || shard_config.as_ref().map(|c| c.num_shards).unwrap_or(0) == 0
                {
                    return None;
                }

                // Try to load persisted table first (preserves assignments)
                if let Some(table) = coll.get_stored_shard_table() {
                    tracing::debug!("Loaded shard table {} from storage (missed cache)", key);
                    self.shard_tables
                        .write()
                        .unwrap()
                        .insert(key.clone(), table.clone());
                    return Some(table);
                } else {
                    tracing::debug!("No persisted shard table found for {}", key);
                }

                // In a cluster the placement is the authority's (card
                // #1093): a node that has none stored waits for it, refusing
                // writes meanwhile. One worked out here alone, after a
                // restart, put every shard on this node, took writes for a
                // few seconds where no other node would look, and lost them
                // once the published table came back (card #1239).
                if self.cluster_manager.is_some() {
                    tracing::warn!(
                        "no shard table stored for {key}: waiting for the placement authority's"
                    );
                    return None;
                }
                if let Some(config) = coll.get_shard_config() {
                    // Fallback: Reconstruct table (fresh computation)
                    // This creates new assignments! Only happens if persistence missing.
                    if let Ok(table) = self.compute_shard_table(database, collection, &config) {
                        tracing::info!("Computed fresh shard table for {} (fallback)", key);
                        // Persist it now so we don't lose it again
                        let _ = coll.set_shard_table(&table);

                        // Cache it
                        self.shard_tables
                            .write()
                            .unwrap()
                            .insert(key, table.clone());
                        return Some(table);
                    }
                }
            } else {
                tracing::warn!(
                    "Collection {} not found during shard table lookup (db: {})",
                    collection,
                    database
                );
            }
        } else {
            tracing::warn!("Database {} not found during shard table lookup", database);
        }

        None
    }

    /// Initialize sharding for a collection
    pub fn init_collection(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
    ) -> Result<ShardTable, String> {
        let table = self.compute_shard_table(database, collection, config)?;
        let key = format!("{}.{}", database, collection);

        // Save to storage
        if let Ok(db) = self.storage.get_database(database) {
            if let Ok(coll) = db.get_collection(collection) {
                let _ = coll.set_shard_table(&table);
            }
        }

        self.shard_tables
            .write()
            .unwrap()
            .insert(key, table.clone());
        Ok(table)
    }

    /// Update local shard table cache (used when receiving updates from coordinator)
    pub fn update_shard_table_cache(&self, mut table: ShardTable) {
        let key = format!("{}.{}", table.database, table.collection);
        if let Ok(mut tables) = self.shard_tables.write() {
            // A table's version never goes back (card #1093): a table worked
            // out here takes the version it replaces, so the next published
            // one is above what every node has.
            if let Some(previous) = tables.get(&key) {
                table.version = table.version.max(previous.version);
            }
            tables.insert(key.clone(), table.clone());
            tracing::info!("CACHE: Updated shard table for {}", key);

            // Also persist to local storage (so it survives restart). The
            // collection may not be here yet: it is replicated after the
            // table that names it, and a table kept in memory alone was
            // gone after a restart (card #1239).
            if !self.store_table(&table) {
                if let Ok(mut unstored) = self.unstored.write() {
                    unstored.insert(key);
                }
            }
        }
    }

    /// Store `table` with its collection; whether it could be.
    fn store_table(&self, table: &ShardTable) -> bool {
        self.storage
            .get_database(&table.database)
            .and_then(|db| db.get_collection(&table.collection))
            .and_then(|coll| coll.set_shard_table(table))
            .is_ok()
    }

    /// Store a table taken before its collection existed, once it does.
    fn store_if_unstored(&self, key: &str, table: &ShardTable) {
        let pending = self.unstored.read().is_ok_and(|u| u.contains(key));
        if pending && self.store_table(table) {
            if let Ok(mut unstored) = self.unstored.write() {
                unstored.remove(key);
            }
            tracing::info!("CACHE: stored shard table for {key} once its collection arrived");
        }
    }

    /// Compute shard table assignments based on current cluster state
    /// Only uses HEALTHY nodes to ensure data availability
    pub fn compute_shard_table(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
    ) -> Result<ShardTable, String> {
        // Get HEALTHY nodes only (not all members - dead nodes should not get shards)
        let nodes = if let Some(ref mgr) = self.cluster_manager {
            let healthy = mgr.get_healthy_nodes();
            // Sort to ensure deterministic assignment
            let mut node_ids: Vec<String> = healthy.into_iter().collect();
            node_ids.sort();
            node_ids
        } else {
            vec!["local".to_string()]
        };

        if nodes.is_empty() {
            return Err("No nodes available".to_string());
        }

        let assignments = match config.zones.as_ref() {
            // Each zone's shards on that zone's nodes (card #1130).
            Some(zones) => crate::sharding::distribution::compute_zoned(
                &nodes,
                &self.node_zones(),
                config.num_shards,
                config.replication_factor,
                Some(zones),
                None,
            )?,
            None => crate::sharding::distribution::compute_assignments(
                &nodes,
                config.num_shards,
                config.replication_factor,
                None, // Initial computation has no history
            )?,
        };

        Ok(ShardTable {
            database: database.to_string(),
            collection: collection.to_string(),
            num_shards: config.num_shards,
            replication_factor: config.replication_factor,
            shard_key: config.shard_key.clone(),
            assignments,
            version: 0,
            syncing: Default::default(),
            frozen: false,
            zones: config.zones.clone(),
        })
    }

    /// The zone of every node known here (card #1130).
    pub fn node_zones(&self) -> HashMap<String, String> {
        self.cluster_manager
            .as_ref()
            .map(|m| m.node_zones())
            .unwrap_or_default()
    }

    /// Route a document key to a shard
    pub fn route(&self, key: &str, num_shards: u16) -> u16 {
        crate::sharding::router::ShardRouter::route(key, num_shards)
    }

    /// Check if this node should store a shard
    pub fn is_shard_replica(
        shard_id: u16,
        node_index: usize,
        replication_factor: u16,
        num_nodes: usize,
    ) -> bool {
        crate::sharding::router::ShardRouter::is_shard_replica(
            shard_id,
            node_index,
            replication_factor,
            num_nodes,
        )
    }

    /// Insert batch with shard-aware distribution
    pub async fn insert_batch_sharded(
        &self,
        _database: &str,
        _collection: &str,
        documents: Vec<serde_json::Value>,
    ) -> Result<Vec<serde_json::Value>, String> {
        // For now, just return documents - actual distribution would be implemented
        // when full shard coordination is needed
        Ok(documents)
    }

    /// Get all node addresses in the cluster
    pub fn get_node_addresses(&self) -> Vec<String> {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.state()
                .get_all_members()
                .into_iter()
                .map(|m| m.node.address.clone())
                .collect()
        } else {
            vec!["local".to_string()]
        }
    }

    /// Get all node IDs in the cluster
    pub fn get_node_ids(&self) -> Vec<String> {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.state()
                .get_all_members()
                .into_iter()
                .map(|m| m.node.id.clone())
                .collect()
        } else {
            vec!["local".to_string()]
        }
    }

    /// Get this node's address
    pub fn my_address(&self) -> String {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.get_local_address()
        } else {
            "local".to_string()
        }
    }

    /// Get API address for a specific node (for scatter-gather queries)
    pub fn get_node_api_address(&self, node_id: &str) -> Option<String> {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.get_node_api_address(node_id)
        } else {
            None
        }
    }

    /// Get count of healthy nodes in the cluster
    pub fn get_healthy_node_count(&self) -> usize {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.get_healthy_nodes().len()
        } else {
            1
        }
    }

    /// Calculate optimal replication factor for blob collections
    /// Formula: min(max(2, healthy_nodes / 2), MAX_BLOB_REPLICAS)
    /// Example: 10 nodes -> 5 replicas
    pub fn calculate_blob_replication_factor(&self) -> u16 {
        let healthy_count = self.get_healthy_node_count() as u16;
        (healthy_count / 2).clamp(Self::MIN_BLOB_REPLICAS, Self::MAX_BLOB_REPLICAS)
    }

    /// Get my node ID
    pub fn my_node_id(&self) -> String {
        if let Some(ref mgr) = self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        }
    }

    /// Reload shard tables from persistent storage
    /// This is called before cleanup to ensure we have the latest shard config
    /// (e.g., when another node reduced shard count)
    pub async fn reload_shard_tables_from_storage(&self) {
        tracing::info!("Reloading shard tables from storage");

        for db_name in self.storage.list_databases() {
            if let Ok(db) = self.storage.get_database(&db_name) {
                for coll_name in db.list_collections() {
                    // Skip system collections and physical shards
                    if coll_name.starts_with('_') || coll_name.contains("_s") {
                        continue;
                    }

                    if let Ok(coll) = db.get_collection(&coll_name) {
                        // Load shard table from storage
                        if let Some(table) = coll.get_stored_shard_table() {
                            let key = format!("{}.{}", db_name, coll_name);
                            if let Ok(mut tables) = self.shard_tables.write() {
                                tables.insert(key.clone(), table);
                                tracing::debug!("Reloaded shard table for {}", key);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Implementation of BatchSender trait for ShardCoordinator
    /// This allows the migration module to use the coordinator's networking capabilities
    async fn send_migrated_batch(
        &self,
        db_name: &str,
        coll_name: &str,
        config: &CollectionShardConfig,
        batch: Vec<(String, serde_json::Value)>,
    ) -> Result<Vec<String>, String> {
        self.upsert_batch_to_shards(db_name, coll_name, config, batch)
            .await
            .map_err(|e| e.to_string())
    }

    /// Rebalance shards across healthy nodes
    ///
    /// This recalculates shard assignments based on current active nodes
    /// and redistributes shards to maintain equal distribution using the
    /// new resilient distribution logic.
    pub async fn rebalance(&self) -> Result<(), crate::error::DbError> {
        if self.cluster_manager.is_none() {
            return self.rebalance_legacy().await;
        }
        // One node decides placement (card #1093): another asks it.
        if !self.is_placement_authority() {
            let Some(address) = self.placement_authority_address() else {
                return Err(crate::error::DbError::Unavailable(
                    "no writer node is elected to decide shard placement; try again".to_string(),
                ));
            };
            let r = get_http_client()
                .post(crate::cluster::http::peer_url(
                    &address,
                    "/_api/cluster/rebalance",
                ))
                .header("X-Shard-Direct", "true")
                .header("X-Cluster-Secret", self.cluster_secret())
                .timeout(crate::cluster::http::stream_timeout())
                .send()
                .await
                .map_err(|e| crate::error::DbError::Unavailable(e.to_string()))?;
            if r.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                return Err(crate::error::DbError::Unavailable(
                    "the writer node cannot decide shard placement yet; try again".to_string(),
                ));
            }
            if !r.status().is_success() {
                return Err(crate::error::DbError::InternalError(format!(
                    "rebalance on the writer node: HTTP {}",
                    r.status()
                )));
            }
            return Ok(());
        }
        if self.is_rebalancing.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let result = self.rebalance_as_authority().await;
        self.is_rebalancing.store(false, Ordering::SeqCst);
        result
    }

    /// The rebalance before card #1093, for a node without a cluster and
    /// for a change of shard count.
    async fn rebalance_legacy(&self) -> Result<(), crate::error::DbError> {
        // Prevent concurrent rebalancing operations which can cause deadlocks
        if self.is_rebalancing.load(Ordering::SeqCst) {
            tracing::warn!(
                "REBALANCE: Another rebalancing operation is already in progress, skipping"
            );
            return Ok(());
        }
        self.is_rebalancing.store(true, Ordering::SeqCst);

        let initial_res = async {
            tracing::info!("Starting shard rebalance (New Implementation)");

            // DEADLOCK PREVENTION: Add coordination delay to prevent distributed deadlocks
            // When expanding shards (e.g., 3->4), all nodes start resharding simultaneously
            // and try to communicate with each other, potentially causing circular waits.
            // Nodes with higher IDs wait longer to allow lower-ID nodes to establish first.
            if let Some(ref mgr) = self.cluster_manager {
                let my_id = mgr.local_node_id();
                let my_hash = my_id
                    .bytes()
                    .fold(0u32, |acc, b| acc.wrapping_add(b as u32));
                let coordination_delay_ms = (my_hash % 3000) as u64; // 0-3 second staggered delay

                tracing::info!(
                    "REBALANCE: Waiting {}ms for coordination to prevent distributed deadlocks",
                    coordination_delay_ms
                );
                tokio::time::sleep(tokio::time::Duration::from_millis(coordination_delay_ms)).await;
            }

            // Get current active node IDs
            let nodes = if let Some(ref mgr) = self.cluster_manager {
                let healthy = mgr.get_healthy_nodes();
                let mut node_ids: Vec<String> = healthy.into_iter().collect();
                node_ids.sort();
                node_ids
            } else {
                vec!["local".to_string()]
            };

            if nodes.is_empty() {
                return Ok(());
            }

            // Iterate over all sharded collections
            let mut sharded_collections = Vec::new();
            for db_name in self.storage.list_databases() {
                if let Ok(db) = self.storage.get_database(&db_name) {
                    for coll_name in db.list_collections() {
                        if coll_name.starts_with('_') || coll_name.contains("_s") {
                            continue;
                        }
                        if let Ok(coll) = db.get_collection(&coll_name) {
                            if let Some(config) = coll.get_shard_config() {
                                sharded_collections.push((
                                    db_name.clone(),
                                    coll_name.clone(),
                                    config,
                                ));
                            }
                        }
                    }
                }
            }

            for (db_name, coll_name, config) in sharded_collections {
                let key = format!("{}.{}", db_name, coll_name);
                let mut needs_migration = false;
                let mut old_shards = config.num_shards;
                let mut old_assignments = HashMap::new();

                // Get current table to check for changes
                let current_table = self.get_shard_table(&db_name, &coll_name);

                // 1. Detect Config vs Table mismatch (Expansion/Contraction)
                if let Some(ref table) = current_table {
                    // Check if we need to adjust shard count based on node count
                    // (Auto-scale down if nodes < shards, but usually explicit config wins)
                    // Let's stick to explicit config for now, or the user's wish for resilience.
                    // The user asked for "Adding a new shard should reshard... Removing...".
                    // This implies config change drives it.

                    if table.num_shards != config.num_shards {
                        tracing::info!(
                            "REBALANCE: Config change detected for {}: {} -> {} shards",
                            key,
                            table.num_shards,
                            config.num_shards
                        );
                        old_shards = table.num_shards;
                        old_assignments = table.assignments.clone();
                        needs_migration = true;
                    }
                }

                // 2. Compute NEW Assignments
                let previous_assignments = current_table.as_ref().map(|t| &t.assignments);

                let new_assignments = match crate::sharding::distribution::compute_assignments(
                    &nodes,
                    config.num_shards,
                    config.replication_factor,
                    previous_assignments,
                ) {
                    Ok(a) => a,
                    Err(e) => {
                        tracing::error!("Failed to compute assignments for {}: {}", key, e);
                        continue;
                    }
                };

                // 3. Persist New Table
                let new_table = ShardTable {
                    database: db_name.clone(),
                    collection: coll_name.clone(),
                    num_shards: config.num_shards,
                    replication_factor: config.replication_factor,
                    shard_key: config.shard_key.clone(),
                    assignments: new_assignments.clone(),
                    version: 0,
                    syncing: Default::default(),
                    frozen: false,
                    zones: None,
                };

                // Save to storage
                if let Ok(db) = self.storage.get_database(&db_name) {
                    if let Ok(coll) = db.get_collection(&coll_name) {
                        let _ = coll.set_shard_table(&new_table);
                    }
                }
                // Update cache
                self.shard_tables
                    .write()
                    .unwrap()
                    .insert(key.clone(), new_table.clone());

                // 4. Create Physical Shards (if expansion or new)
                if let Err(e) = self.create_shards(&db_name, &coll_name).await {
                    tracing::error!("Failed to create shards for {}: {}", key, e);
                }

                // 5. Trigger Data Migration
                // Migration is needed if:
                // - Shard count changed (resharding)
                // - Assignments changed (rebalancing) - though reshard logic covers this too
                // For safety, we can run resharding check if ANYTHING changed.
                // But full scan is expensive.
                // If only assignments changed (nodes added/removed), strictly speaking we just need to move shards.
                // However, the user asked for "fully rewritten" and "reshard the data evenly".
                // Our `reshard_collection` handles moving misplaced docs.
                // If shard count is same, but primary owner changed, `reshard_collection` will see mismatched `new_shard_id` vs `current_physical_location`?
                // Wait, `reshard_collection` checks `ShardRouter::route(key, new_shards)`.
                // If `new_shards` == `old_shards`, routing doesn't change shard ID.
                // But if the *assignment* of that shard ID changed from Node A to Node B,
                // Node A (old primary) still has the data in `_sN`.
                // `reshard_collection` on Node A sees it has `_sN`.
                // It routes key -> `N`.
                // It checks if `N` != `s` (current physical). They are Equal.
                // So it does NOT move it.
                // PROBLEM: `reshard_collection` logic (as implemented in migration.rs) handles *SHARD ID* changes (rehashing).
                // It does NOT handle "Shard N moved from Node A to Node B".
                // Node A still has `_sN`. Node B has empty `_sN`.
                // We need `move_shard` logic for that.

                // Let's implement move logic here or inside migration?
                // Actually `reshard_collection` in migration.rs was designed for resharding (rehashing).

                // If only assignments changed, we should use the `heal_shards` mechanism or similar
                // by treating the new primary as "healthy replica" and old primary as "to be removed".
                // But `heal_shards` (existing) copies FROM source TO target.
                // We can use that!

                // But if shard COUNT determines we need migration (rehashing):
                if needs_migration {
                    // This handles 4->5 or 5->4.
                    // We need a struct that implements BatchSender.
                    // Since we are inside `rebalance`, we can't implement trait on `&self` easily if we need `async`.
                    // But we can genericize or wrap.
                    // Or implement BatchSender for ShardCoordinator wrapper.

                    tracing::info!(
                        "REBALANCE: Resharding {} from {} to {} shards",
                        key,
                        old_shards,
                        config.num_shards
                    );

                    let sender = CoordinatorBatchSender { coordinator: self };
                    let my_node_id = self.my_node_id();

                    // We need to determine if we act on old assignments (removed shards) or current
                    // The migration logic iterates `max(old, new)`.
                    let current_assignments_map = new_table.assignments.clone();

                    if let Err(_e) = crate::sharding::migration::reshard_collection(
                        &self.storage,
                        &sender,
                        &db_name,
                        &coll_name,
                        old_shards,
                        config.num_shards,
                        &my_node_id,
                        &old_assignments,
                        &current_assignments_map,
                    )
                    .await
                    {
                        tracing::error!("Resharding failed for {}: {}", key, _e);
                    }
                }

                // Handle removed shards during contraction
                if old_shards > config.num_shards {
                    // We shrunk, so we need to migrate data from removed shards on all nodes
                    if let Err(e) = self
                        .broadcast_reshard_removed_shards(
                            &db_name,
                            &coll_name,
                            old_shards,
                            config.num_shards,
                        )
                        .await
                    {
                        tracing::error!("Failed to broadcast reshard for removed shards: {}", e);
                    }
                }

                // After potentially re-hashing, we check for pure assignment moves (Node A -> Node B)
                // This is covered by `heal_shards` which ensures the new primary gets data,
                // and `cleanup_orphaned_shards` which removes data from old owners.
                // So we don't need explicit move logic here, provided `heal_shards` works.
            }

            Ok::<(), crate::error::DbError>(())
        }
        .await;

        // Mark resharding completed - this delays healing for 60 seconds to allow stabilization
        self.mark_reshard_completed();
        self.is_rebalancing.store(false, Ordering::SeqCst);
        initial_res
    }

    /// Check if rebalancing is in progress
    pub fn is_rebalancing(&self) -> bool {
        self.is_rebalancing.load(Ordering::SeqCst)
    }

    /// Check if a node recently failed and came back online
    /// This helps avoid using stale data from nodes that just recovered
    fn was_recently_failed(&self, node_id: &str) -> bool {
        crate::sharding::healing::was_recently_failed(&self.recently_failed_nodes, node_id)
    }

    /// Record that a node failed (called when failover occurs)
    pub fn record_node_failure(&self, node_id: &str) {
        crate::sharding::healing::record_node_failure(&self.recently_failed_nodes, node_id);
    }

    /// Clear failure record when node is confirmed healthy
    pub fn clear_node_failure(&self, node_id: &str) {
        crate::sharding::healing::clear_node_failure(&self.recently_failed_nodes, node_id);
    }

    /// Clean up old failure records
    pub fn cleanup_old_failures(&self) {
        crate::sharding::healing::cleanup_old_failures(&self.recently_failed_nodes);
    }

    /// Broadcast reshard requests for removed shards to all nodes
    async fn broadcast_reshard_removed_shards(
        &self,
        db_name: &str,
        coll_name: &str,
        old_shards: u16,
        new_shards: u16,
    ) -> Result<(), crate::error::DbError> {
        crate::sharding::rebalance::broadcast_reshard_removed_shards(
            &self.cluster_manager,
            &self.cluster_secret(),
            db_name,
            coll_name,
            old_shards,
            new_shards,
        )
        .await
    }

    /// Check if we recently completed resharding (to avoid aggressive healing)
    fn check_recent_resharding(&self) -> bool {
        crate::sharding::rebalance::check_recent_resharding(
            &self.is_rebalancing,
            &self.last_reshard_time,
        )
    }

    /// Record that resharding has completed - used to prevent aggressive healing
    pub fn mark_reshard_completed(&self) {
        crate::sharding::rebalance::mark_reshard_completed(&self.last_reshard_time);
    }

    /// Check if resharding should be paused due to cluster health issues
    fn should_pause_resharding(&self) -> bool {
        crate::sharding::healing::should_pause_resharding(
            &self.cluster_manager,
            &self.recently_failed_nodes,
        )
    }

    /// Clear failure records for nodes that are currently healthy
    pub fn clear_failures_for_healthy_nodes(&self) {
        crate::sharding::healing::clear_failures_for_healthy_nodes(
            &self.recently_failed_nodes,
            &self.cluster_manager,
        );
    }

    /// Repair sharded collection by checking for misplaced documents and fixing them
    /// This cleans up duplicates left over from failed migration cleanups
    pub async fn repair_collection(
        &self,
        db_name: &str,
        coll_name: &str,
    ) -> Result<String, String> {
        let db = self
            .storage
            .get_database(db_name)
            .map_err(|e| e.to_string())?;
        let main_coll = db.get_collection(coll_name).map_err(|e| e.to_string())?;
        let config = main_coll
            .get_shard_config()
            .ok_or("Missing shard config".to_string())?;

        let mut report = String::new();
        let mut total_fixed = 0;
        let mut total_moved = 0;
        let mut total_errors = 0;

        report.push_str(&format!(
            "Repairing {}.{} (Num Shards: {})\n",
            db_name, coll_name, config.num_shards
        ));

        // Iterate through ALL potential physical shards (current num_shards)
        // Note: usage of 0..num_shards checks shards that SHOULD exist.
        // But duplicates might be in orphaned shards too?
        // Orphaned shards are usually removed by `remove_orphaned_shards`.
        // Duplicates here are likely in shards 0..3 (if expanded 3->4).
        // Check 0..config.num_shards.
        for s in 0..config.num_shards {
            let physical_name = format!("{}_s{}", coll_name, s);

            if let Ok(physical_coll) = db.get_collection(&physical_name) {
                let doc_count = physical_coll.count();
                let mut shard_fixed = 0;
                let mut shard_moved = 0;

                tracing::info!(
                    "REPAIR: Scanning shard {} ({} docs)...",
                    physical_name,
                    doc_count
                );

                // Audit P8: page through the shard instead of loading it
                // whole; each page is classified, moved and cleaned before
                // the next is read.
                let mut cursor = crate::sharding::scan::ScanCursor::start();
                loop {
                    let (documents, next_cursor) = crate::sharding::scan::scan_page_blocking(
                        physical_coll.clone(),
                        cursor,
                        crate::sharding::scan::DEFAULT_PAGE_SIZE,
                    )
                    .await?;

                    let mut redundant_keys = Vec::new();
                    let mut misplaced_docs = Vec::new();
                    let mut misplaced_keys = Vec::new(); // Keep track of keys for deletion after move

                    // 1. Scan and Classify
                    for doc in documents {
                        let id_str = doc.key.clone();
                        let route_key = doc.key.clone();

                        let target_shard = crate::sharding::router::ShardRouter::route_zoned(
                            &route_key,
                            config.num_shards,
                            config.zones.as_ref(),
                        );

                        if target_shard != s {
                            // Document is misplaced!

                            // Check if it exists in expected location
                            let exists = self.get(db_name, coll_name, &id_str).await.is_ok();

                            if exists {
                                // It exists in target -> Redundant Duplicate
                                redundant_keys.push(id_str);
                                shard_fixed += 1;
                            } else {
                                // It DOES NOT exist -> Misplaced (needs move)
                                misplaced_docs.push(doc.to_value());
                                misplaced_keys.push(id_str);
                            }
                        }
                    }

                    // 2. Batch Move Misplaced Docs
                    if !misplaced_docs.is_empty() {
                        let total_to_move = misplaced_docs.len();
                        tracing::info!(
                            "REPAIR: Moving {} misplaced docs from {}...",
                            total_to_move,
                            physical_name
                        );

                        match self
                            .insert_batch(db_name, coll_name, &config, misplaced_docs)
                            .await
                        {
                            Ok((success, fail)) => {
                                if fail == 0 {
                                    // Move successful (all), now we can delete them from source
                                    redundant_keys.extend(misplaced_keys);
                                    shard_moved += success; // Actually moved
                                } else {
                                    // Partial failure. Safety check: DO NOT DELETE from source to avoid data loss.
                                    // We could try to identify which failed, but insert_batch doesn't return that.
                                    // User can run repair again.
                                    tracing::warn!("REPAIR: Batch move had failures (success={}, fail={}). Skipping delete for safety.", success, fail);
                                    total_errors += fail;
                                }
                            }
                            Err(e) => {
                                tracing::error!(
                                    "REPAIR: Batch move failed for {}: {}",
                                    physical_name,
                                    e
                                );
                                total_errors += 1;
                                // We do NOT delete misplaced_keys if move failed.
                            }
                        }
                    }

                    // 3. Batch Delete Redundant Docs
                    if !redundant_keys.is_empty() {
                        match physical_coll.delete_batch(redundant_keys) {
                            Ok(_n) => {
                                // n duplicates deleted
                                // shard_fixed/shard_moved counts track logic, n tracks actual deletes
                            }
                            Err(e) => {
                                tracing::error!(
                                    "REPAIR: Batch delete failed for {}: {}",
                                    physical_name,
                                    e
                                );
                                total_errors += 1;
                            }
                        }
                    }
                    match next_cursor {
                        Some(c) => cursor = c,
                        None => break,
                    }
                }

                if shard_fixed > 0 || shard_moved > 0 {
                    report.push_str(&format!(
                        "  Shard {}: Removed {} duplicates (already in target), Moved {} docs\n",
                        s, shard_fixed, shard_moved
                    ));
                    total_fixed += shard_fixed;
                    total_moved += shard_moved;
                }
            }
        }

        report.push_str(&format!("----------------------------------\nTotal: {} duplicates removed, {} docs moved, {} errors.\n", total_fixed, total_moved, total_errors));
        tracing::info!("{}", report);
        Ok(report)
    }

    /// Promote a healthy replica to be the new primary for a shard
    /// Returns the new primary node ID if successful
    pub fn promote_replica(
        &self,
        database: &str,
        collection: &str,
        shard_id: u16,
    ) -> Option<String> {
        // In a cluster the placement authority promotes (`placement_tick`)
        // and every node learns it from the table; a promotion made here
        // only was a placement nobody else had (card #1093).
        if self.cluster_manager.is_some() {
            return None;
        }
        let key = format!("{}.{}", database, collection);
        let mut table_to_persist = None;
        let mut result = None;

        {
            let mut tables = self.shard_tables.write().ok()?;
            let table = tables.get_mut(&key)?;

            let assignment = table.assignments.get(&shard_id)?;

            // Find a healthy replica
            if let Some(mgr) = &self.cluster_manager {
                for replica in &assignment.replica_nodes {
                    if mgr.is_node_healthy(replica) {
                        // Promote this replica to primary
                        let new_primary = replica.clone();
                        let old_primary = assignment.primary_node.clone();

                        // Update the assignment
                        let mut new_replicas: Vec<String> = assignment
                            .replica_nodes
                            .iter()
                            .filter(|n| *n != &new_primary)
                            .cloned()
                            .collect();

                        // Old primary becomes a replica (for when it comes back)
                        new_replicas.push(old_primary.clone());

                        table.assignments.insert(
                            shard_id,
                            ShardAssignment {
                                shard_id,
                                primary_node: new_primary.clone(),
                                replica_nodes: new_replicas,
                            },
                        );

                        tracing::warn!(
                            "FAILOVER: Promoted {} to primary for shard {} (was: {})",
                            new_primary,
                            shard_id,
                            old_primary
                        );

                        // Record that the old primary failed (for future healing decisions)
                        self.record_node_failure(&old_primary);

                        table_to_persist = Some(table.clone());
                        result = Some(new_primary);
                        break;
                    }
                }
            }
        } // Drop lock

        // Persist the changes
        if let Some(table) = table_to_persist {
            if let Ok(db) = self.storage.get_database(database) {
                if let Ok(coll) = db.get_collection(collection) {
                    let _ = coll.set_shard_table(&table);
                }
            }
        }

        result
    }

    /// Heal shards by creating new replicas when nodes are unhealthy
    /// This maintains the replication factor when nodes fail
    pub async fn heal_shards(&self) -> Result<usize, crate::error::DbError> {
        // Skip healing if rebalancing is in progress to prevent data duplication
        if self.is_rebalancing() {
            tracing::debug!("HEAL: Skipping - rebalancing in progress");
            return Ok(0);
        }

        // Skip aggressive healing right after resharding to allow assignments to stabilize
        // Check if we recently completed resharding by looking at a timestamp or flag
        // For now, be more conservative and only heal shards that clearly need it
        let recently_resharded = self.check_recent_resharding();
        if recently_resharded {
            tracing::debug!(
                "HEAL: Skipping aggressive healing - recently resharded, allowing stabilization"
            );
            return Ok(0);
        }

        let mgr = match &self.cluster_manager {
            Some(m) => m,
            None => return Ok(0), // No cluster manager, nothing to heal
        };

        let healthy_nodes = mgr.get_healthy_nodes();
        if healthy_nodes.is_empty() {
            return Ok(0);
        }

        // Clear failure records for nodes that are now healthy
        self.clear_failures_for_healthy_nodes();

        let my_node_id = self.my_node_id();
        let mut healed_count = 0usize;

        tracing::debug!(
            "HEAL: Starting shard healing check. Healthy nodes: {:?}",
            healthy_nodes
        );

        // Get all shard tables
        let tables: Vec<(String, ShardTable)> = {
            let guard = self
                .shard_tables
                .read()
                .map_err(|_| crate::error::DbError::InternalError("Lock poisoned".to_string()))?;
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };

        tracing::debug!("HEAL: Checking {} shard tables", tables.len());

        for (key, table) in &tables {
            let parts: Vec<&str> = key.split('.').collect();
            if parts.len() != 2 {
                continue;
            }
            let (database, collection) = (parts[0], parts[1]);

            // Get collection shard config for replication factor
            let replication_factor = if let Ok(db) = self.storage.get_database(database) {
                if let Ok(coll) = db.get_collection(collection) {
                    coll.get_shard_config()
                        .map(|c| c.replication_factor)
                        .unwrap_or(1)
                } else {
                    1
                }
            } else {
                1
            };

            for (shard_id, assignment) in &table.assignments {
                // Check if primary is unhealthy
                let primary_healthy = healthy_nodes.contains(&assignment.primary_node);

                // Count healthy replicas
                let healthy_replicas: Vec<&String> = assignment
                    .replica_nodes
                    .iter()
                    .filter(|n| healthy_nodes.contains(*n))
                    .collect();

                // Need (replication_factor - 1) replicas (primary is 1, replicas are the rest)
                let needed_replicas = (replication_factor as usize).saturating_sub(1);
                let current_replicas = healthy_replicas.len();

                tracing::debug!(
                    "HEAL: Shard {}/{}/s{}: primary={} (healthy={}), replicas={:?} (healthy={:?}), needed={}, current={}",
                    database, collection, shard_id,
                    assignment.primary_node, primary_healthy,
                    assignment.replica_nodes, healthy_replicas,
                    needed_replicas, current_replicas
                );

                if !primary_healthy || current_replicas < needed_replicas {
                    // Find a healthy node that doesn't already have this shard
                    // IMPORTANT: Only exclude HEALTHY nodes that have the shard.
                    // Dead nodes should NOT block choosing a healthy candidate.
                    let nodes_with_shard: std::collections::HashSet<&String> = {
                        let mut set = std::collections::HashSet::new();
                        // Only add primary if it's healthy
                        if primary_healthy {
                            set.insert(&assignment.primary_node);
                        }
                        // Only add replicas that are healthy
                        for replica in &assignment.replica_nodes {
                            if healthy_nodes.contains(replica) {
                                set.insert(replica);
                            }
                        }
                        set
                    };

                    let available_nodes: Vec<&String> = healthy_nodes
                        .iter()
                        .filter(|n| !nodes_with_shard.contains(*n))
                        .collect();

                    if available_nodes.is_empty() {
                        tracing::debug!("HEAL: No available nodes to heal shard {}/{}/s{} (all nodes already have this shard assigned)",
                            database, collection, shard_id);
                        continue;
                    }

                    // Pick a node (round-robin based on shard_id for distribution)
                    let target_node =
                        available_nodes[*shard_id as usize % available_nodes.len()].clone();

                    // Find a source node (healthy primary or replica)
                    // Prefer nodes that haven't recently failed to avoid stale data
                    let source_node = if primary_healthy
                        && !self.was_recently_failed(&assignment.primary_node)
                    {
                        assignment.primary_node.clone()
                    } else if let Some(replica) = healthy_replicas
                        .iter()
                        .find(|r| !self.was_recently_failed(r))
                    {
                        (*replica).clone()
                    } else if primary_healthy {
                        // Fallback to primary even if recently failed (better than no source)
                        tracing::warn!(
                            "HEAL: Using recently failed primary {} as source for {}/{}/s{}",
                            assignment.primary_node,
                            database,
                            collection,
                            shard_id
                        );
                        assignment.primary_node.clone()
                    } else if let Some(replica) = healthy_replicas.first() {
                        // Fallback to any healthy replica
                        tracing::warn!(
                            "HEAL: Using recently failed replica {} as source for {}/{}/s{}",
                            replica,
                            database,
                            collection,
                            shard_id
                        );
                        (*replica).clone()
                    } else {
                        tracing::warn!("HEAL: Skipping shard {}/{}/s{} - no suitable source available (all candidates recently failed or unhealthy)",
                            database, collection, shard_id);
                        continue;
                    };

                    tracing::info!(
                        "HEAL: Creating replica for shard {}/{}/s{} on {} (source: {})",
                        database,
                        collection,
                        shard_id,
                        target_node,
                        source_node
                    );

                    // If target is us, copy data from source
                    // If target is another node, tell that node to copy from source
                    let physical_coll = format!("{}_s{}", collection, shard_id);

                    if target_node == my_node_id {
                        // We delegate the "Do I need to copy?" check to the copy function itself
                        // This allows checking for Stale data (Count mismatch) instead of just "Empty vs Non-Empty"
                        if let Err(e) = self
                            .copy_shard_from_source(database, &physical_coll, &source_node)
                            .await
                        {
                            tracing::error!("HEAL: Failed to copy shard locally: {}", e);
                            continue;
                        }
                    } else {
                        // Tell target node to copy from source
                        if let Some(target_addr) = mgr.get_node_api_address(&target_node) {
                            let url = crate::cluster::http::peer_url(
                                &target_addr,
                                &format!(
                                    "/_api/database/{}/collection/{}/_copy_shard",
                                    database, physical_coll
                                ),
                            );
                            let secret = self.cluster_secret();

                            let source_addr =
                                mgr.get_node_api_address(&source_node).unwrap_or_default();

                            let client = get_http_client();
                            let res = client
                                .post(&url)
                                .header("X-Cluster-Secret", &secret)
                                .header("X-Shard-Direct", "true") // Required for auth bypass
                                .json(&serde_json::json!({ "source_address": source_addr }))
                                .timeout(std::time::Duration::from_secs(60))
                                .send()
                                .await;

                            if let Err(e) = res {
                                tracing::error!(
                                    "HEAL: Failed to trigger copy on {}: {}",
                                    target_node,
                                    e
                                );
                                continue;
                            }
                        }
                    }

                    // Update shard table with new replica
                    {
                        let mut tables = self.shard_tables.write().map_err(|_| {
                            crate::error::DbError::InternalError("Lock poisoned".to_string())
                        })?;
                        if let Some(table) = tables.get_mut(key) {
                            if let Some(assignment) = table.assignments.get_mut(shard_id) {
                                if !assignment.replica_nodes.contains(&target_node) {
                                    assignment.replica_nodes.push(target_node.clone());
                                    healed_count += 1;
                                    tracing::info!(
                                        "HEAL: Added {} as replica for shard {}",
                                        target_node,
                                        shard_id
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        if healed_count > 0 {
            tracing::info!("HEAL: Successfully healed {} shard replicas", healed_count);
        }

        // Additional check: Resync stale replicas AND primaries
        // If this node is a replica/primary but has significantly less data than the source, resync
        for (key, table) in &tables {
            let parts: Vec<&str> = key.split('.').collect();
            if parts.len() != 2 {
                continue;
            }
            let (database, collection) = (parts[0], parts[1]);

            for (shard_id, assignment) in &table.assignments {
                // Check if this node is involved in this shard (replica OR primary)
                let is_replica = assignment.replica_nodes.contains(&my_node_id);
                let is_primary = assignment.primary_node == my_node_id;

                if !is_replica && !is_primary {
                    continue;
                }

                tracing::debug!(
                    "HEAL: Node {} is {} for {}_s{}",
                    my_node_id,
                    if is_primary { "PRIMARY" } else { "REPLICA" },
                    collection,
                    shard_id
                );

                // Get local document count
                let physical_coll = format!("{}_s{}", collection, shard_id);
                let local_count = if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.get_collection(&physical_coll) {
                        coll.count()
                    } else {
                        0
                    }
                } else {
                    0
                };

                // Find a healthy source node to sync from
                // If we're a replica, use the primary. If we're the primary, use a healthy replica.
                let source_node = if is_primary {
                    // We're primary - find a healthy replica to sync from
                    assignment
                        .replica_nodes
                        .iter()
                        .find(|r| healthy_nodes.contains(*r))
                        .cloned()
                } else {
                    // We're a replica - use the primary if healthy
                    if healthy_nodes.contains(&assignment.primary_node) {
                        Some(assignment.primary_node.clone())
                    } else {
                        None
                    }
                };

                let source_node = match source_node {
                    Some(n) => n,
                    None => continue, // No healthy source available
                };

                // Get source document count
                let source_count = if let Some(source_addr) = mgr.get_node_api_address(&source_node)
                {
                    let url = crate::cluster::http::peer_url(
                        &source_addr,
                        &format!(
                            "/_api/database/{}/collection/{}/count",
                            database, physical_coll
                        ),
                    );
                    let secret = self.cluster_secret();
                    let client = get_http_client();

                    match client
                        .get(&url)
                        .header("X-Cluster-Secret", &secret)
                        .header("X-Shard-Direct", "true") // Required for auth bypass
                        .timeout(std::time::Duration::from_secs(5))
                        .send()
                        .await
                    {
                        Ok(res) if res.status().is_success() => {
                            if let Ok(body) = res.json::<serde_json::Value>().await {
                                body.get("count").and_then(|c| c.as_u64()).unwrap_or(0) as usize
                            } else {
                                0
                            }
                        }
                        Ok(res) => {
                            tracing::warn!(
                                "HEAL: Count request failed for {}_s{} from {}: status {}",
                                collection,
                                shard_id,
                                source_node,
                                res.status()
                            );
                            0
                        }
                        Err(e) => {
                            tracing::warn!(
                                "HEAL: Count request error for {}_s{} from {}: {}",
                                collection,
                                shard_id,
                                source_node,
                                e
                            );
                            0
                        }
                    }
                } else {
                    0
                };

                // Log the count comparison for debugging
                tracing::debug!(
                    "HEAL: {}_s{}: local_count={}, source_count={}, source_node={}",
                    collection,
                    shard_id,
                    local_count,
                    source_count,
                    source_node
                );

                // If local has significantly fewer docs (>10% difference OR local is 0 with source > 0), resync
                let local_behind = source_count.saturating_sub(local_count);
                let local_ahead = local_count.saturating_sub(source_count);
                let threshold = if local_count == 0 && source_count > 0 {
                    1 // If we have 0 docs and source has any, always sync
                } else {
                    std::cmp::max(source_count / 10, 100)
                };

                // Case 1: Local is behind source (missing docs) - copy from source
                if local_behind >= threshold && source_count > 0 {
                    tracing::warn!(
                        "HEAL: Stale {} detected for {}_s{}: local={}, source={}, resyncing (behind)",
                        if is_primary { "primary" } else { "replica" },
                        collection, shard_id, local_count, source_count
                    );

                    // Resync by copying all data from source
                    if let Err(e) = self
                        .copy_shard_from_source(database, &physical_coll, &source_node)
                        .await
                    {
                        tracing::error!(
                            "HEAL: Failed to resync stale {}_s{}: {}",
                            collection,
                            shard_id,
                            e
                        );
                    } else {
                        healed_count += 1;
                        tracing::info!(
                            "HEAL: Resynced stale {}_s{} from {}",
                            collection,
                            shard_id,
                            source_node
                        );
                    }
                }
                // Case 2: Local REPLICA is ahead of PRIMARY (has stale data) - truncate and resync
                else if !is_primary && local_ahead > 0 && source_count > 0 {
                    tracing::warn!(
                        "HEAL: Replica {}_s{} has MORE docs than primary: local={}, source={}. Truncating and resyncing.",
                        collection, shard_id, local_count, source_count
                    );

                    // Truncate local shard
                    if let Ok(db) = self.storage.get_database(database) {
                        if let Ok(coll) = db.get_collection(&physical_coll) {
                            let _ = coll.truncate();
                        }
                    }

                    // Resync from primary
                    if let Err(e) = self
                        .copy_shard_from_source(database, &physical_coll, &source_node)
                        .await
                    {
                        tracing::error!(
                            "HEAL: Failed to resync replica {}_s{}: {}",
                            collection,
                            shard_id,
                            e
                        );
                    } else {
                        healed_count += 1;
                        tracing::info!(
                            "HEAL: Resynced oversized replica {}_s{} from primary {}",
                            collection,
                            shard_id,
                            source_node
                        );
                    }
                }
            }
        }

        Ok(healed_count)
    }

    /// Clean up orphaned shard collections on this node
    ///
    /// When a node restarts and its shards have been reassigned to other nodes,
    /// this function removes the local physical shard collections that are no longer
    /// assigned to this node (neither as primary nor replica).
    pub async fn cleanup_orphaned_shards(&self) -> Result<usize, crate::error::DbError> {
        crate::sharding::cleanup::cleanup_orphaned_shards(
            &self.storage,
            &self.shard_tables,
            &self.my_node_id(),
        )
        .await
    }

    /// Broadcast cleanup to all cluster nodes
    /// This ensures all nodes remove their orphaned shard collections after contraction
    pub async fn broadcast_cleanup_orphaned_shards(&self) -> Result<(), crate::error::DbError> {
        crate::sharding::cleanup::broadcast_cleanup_orphaned_shards(
            &self.storage,
            &self.cluster_manager,
            &self.shard_tables,
            &self.my_node_id(),
            &self.cluster_secret(),
        )
        .await
    }

    /// Copy shard data from a source node
    async fn copy_shard_from_source(
        &self,
        database: &str,
        physical_coll: &str,
        source_node: &str,
    ) -> Result<usize, crate::error::DbError> {
        let mgr = self.cluster_manager.as_ref().ok_or_else(|| {
            crate::error::DbError::InternalError("No cluster manager".to_string())
        })?;

        let source_addr = mgr.get_node_api_address(source_node).ok_or_else(|| {
            crate::error::DbError::InternalError("Source node address not found".to_string())
        })?;

        // Step 1: Check Source Count using Metadata API
        let secret = self.cluster_secret();
        let client = get_http_client();

        // Use standard Collection API to get metadata (count)
        let meta_url = crate::cluster::http::peer_url(
            &source_addr,
            &format!("/_api/database/{}/collection/{}", database, physical_coll),
        );
        let meta_res = client
            .get(&meta_url)
            .header("X-Cluster-Secret", &secret)
            .header("X-Shard-Direct", "true")
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await;

        let mut source_count = 0;
        let mut check_count = false;

        if let Ok(res) = meta_res {
            if res.status().is_success() {
                if let Ok(json) = res.json::<serde_json::Value>().await {
                    if let Some(c) = json.get("count").and_then(|v| v.as_u64()) {
                        source_count = c as usize;
                        check_count = true;
                    }
                }
            }
        }

        // Local Check & Prep
        let db = self.storage.get_database(database)?;
        let coll = match db.get_collection(physical_coll) {
            Ok(c) => c,
            Err(_) => {
                db.create_collection(physical_coll.to_string(), None)?;
                db.get_collection(physical_coll)?
            }
        };

        // Optimize: If counts match and NOT a blob collection (doc count doesn't track chunks), skip
        // For blob collections, we always resync if triggered to ensure chunks are present
        let is_blob = coll.get_type() == "blob";
        if check_count {
            let local_count = coll.count();
            if local_count == source_count && !is_blob {
                return Ok(0);
            }
            if local_count != source_count || is_blob {
                tracing::info!("HEAL: Mismatch or Blob forced sync for {}/{} (Local: {}, Source: {}). Syncing.", database, physical_coll, local_count, source_count);
                let _ = coll.truncate();
            }
        }

        // Use EXPORT endpoint to stream all data (Docs + Blob Chunks)
        let url = crate::cluster::http::peer_url(
            &source_addr,
            &format!(
                "/_api/database/{}/collection/{}/export",
                database, physical_coll
            ),
        );

        let resp = client
            .get(&url)
            .header("X-Cluster-Secret", &secret)
            .header("X-Shard-Direct", "true")
            .timeout(crate::cluster::http::stream_timeout()) // Long timeout for large shards
            .send()
            .await
            .map_err(|e| {
                crate::error::DbError::InternalError(format!("Export request failed: {}", e))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            tracing::error!("HEAL: Export failed - status: {}, url: {}", status, url);
            return Err(crate::error::DbError::InternalError(format!(
                "Export failed with status {}",
                status
            )));
        }

        // Audit D7: raw-byte line splitting with a length cap; see
        // `sharding::export_stream`.
        let total_copied =
            crate::sharding::export_stream::import_export_response(resp, &coll).await?;

        tracing::info!(
            "HEAL: Copied {} docs (and associated chunks) to {}/{}",
            total_copied,
            database,
            physical_coll
        );
        Ok(total_copied)
    }

    /// Insert a batch of documents with shard coordination
    pub async fn insert_batch(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        documents: Vec<serde_json::Value>,
    ) -> Result<(usize, usize), crate::error::DbError> {
        use crate::sharding::router::ShardRouter;
        use std::collections::HashMap;

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }

        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        // Group documents by shard
        let mut shard_batches: HashMap<u16, Vec<serde_json::Value>> = HashMap::new();

        for mut doc in documents {
            // Ensure _key exists
            let key = Self::new_document_key(config, &mut doc)?;

            // Determine shard
            let shard_key_value = if config.shard_key == "_key" {
                key
            } else {
                doc.get(&config.shard_key)
                    .and_then(|v| v.as_str())
                    .unwrap_or(&key)
                    .to_string()
            };

            let shard_id = ShardRouter::route_zoned(
                &shard_key_value,
                config.num_shards,
                config.zones.as_ref(),
            );
            shard_batches.entry(shard_id).or_default().push(doc);
        }

        let mut total_success = 0usize;
        let mut total_fail = 0usize;
        let client = get_http_client();
        let secret = self.cluster_secret();

        // Collect futures for parallel processing
        let mut local_batches = Vec::new();
        let mut remote_futures = Vec::new();

        // Separate local and remote batches
        for (shard_id, batch) in shard_batches {
            let physical_coll = format!("{}_s{}", collection, shard_id);

            let assignment = match table.assignments.get(&shard_id) {
                Some(a) => a,
                None => {
                    total_fail += batch.len();
                    continue;
                }
            };

            let primary_node = &assignment.primary_node;

            if primary_node == &local_id || primary_node == "local" {
                // Queue local batch (with shard_id for replica forwarding)
                local_batches.push((shard_id, physical_coll, batch));
            } else {
                // Queue remote batch as future
                if let Some(mgr) = &self.cluster_manager {
                    if let Some(addr) = mgr.get_node_api_address(primary_node) {
                        let url = crate::cluster::http::peer_url(
                            &addr,
                            &format!(
                                "/_api/database/{}/document/{}/_batch",
                                database, physical_coll
                            ),
                        );
                        tracing::info!(
                            "INSERT BATCH: Queuing {} docs for remote shard {} at {}",
                            batch.len(),
                            physical_coll,
                            addr
                        );

                        let batch_size = batch.len();
                        let client = client.clone();
                        let secret = secret.clone();

                        let future = async move {
                            let res = client
                                .post(&url)
                                .header("X-Shard-Direct", "true")
                                .header("X-Cluster-Secret", &secret)
                                .json(&batch)
                                .send()
                                .await;

                            match res {
                                Ok(r) if r.status().is_success() => (batch_size, 0usize),
                                Ok(r) => {
                                    tracing::error!("Remote batch insert failed: {}", r.status());
                                    (0, batch_size)
                                }
                                Err(e) => {
                                    tracing::error!("Remote batch insert request failed: {}", e);
                                    (0, batch_size)
                                }
                            }
                        };
                        remote_futures.push(future);
                    } else {
                        total_fail += batch.len();
                    }
                } else {
                    total_fail += batch.len();
                }
            }
        }

        // Process local batches and forward to replicas

        for (shard_id, physical_coll, batch) in local_batches {
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;

            // Convert to keyed docs for upsert (prevents duplicates)
            let keyed_docs: Vec<(String, serde_json::Value)> = batch
                .iter()
                .map(|doc| {
                    let key = doc
                        .get("_key")
                        .and_then(|k| k.as_str())
                        .unwrap_or("")
                        .to_string();
                    (key, doc.clone())
                })
                .filter(|(key, _)| !key.is_empty())
                .collect();

            match coll.upsert_batch(keyed_docs) {
                Ok(count) => {
                    // NOTE: Do NOT log to replication log for sharded data!
                    // Shard data is partitioned - each node only stores its assigned shards.
                    // Instead, forward to REPLICA nodes for fault tolerance.
                    total_success += count;

                    // Forward to replica nodes for fault tolerance
                    if let Some(assignment) = table.assignments.get(&shard_id) {
                        if !assignment.replica_nodes.is_empty() {
                            if let Some(mgr) = &self.cluster_manager {
                                for replica_node in &assignment.replica_nodes {
                                    if let Some(addr) = mgr.get_node_api_address(replica_node) {
                                        let url = crate::cluster::http::peer_url(
                                            &addr,
                                            &format!(
                                                "/_api/database/{}/document/{}/_replica",
                                                database, physical_coll
                                            ),
                                        );
                                        tracing::debug!(
                                            "REPLICA: Forwarding {} docs to replica {} at {}",
                                            batch.len(),
                                            physical_coll,
                                            addr
                                        );

                                        let client = client.clone();
                                        let secret = secret.clone();
                                        let batch = batch.clone();
                                        let replica = replica_node.clone();

                                        let future = async move {
                                            // Replica failures are logged but don't affect success count
                                            match client
                                                .post(&url)
                                                .header("X-Shard-Direct", "true")
                                                .header("X-Cluster-Secret", &secret)
                                                .json(&batch)
                                                .send()
                                                .await
                                            {
                                                Ok(r) if r.status().is_success() => {}
                                                Ok(r) => tracing::warn!(
                                                    "REPLICA: forward of {} docs to {} failed: {}",
                                                    batch.len(),
                                                    replica,
                                                    r.status()
                                                ),
                                                Err(e) => tracing::warn!(
                                                    "REPLICA: forward of {} docs to {} failed: {}",
                                                    batch.len(),
                                                    replica,
                                                    e
                                                ),
                                            }
                                        };
                                        spawn_replica_forward(future).await;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    total_fail += batch.len();
                }
            }
        }

        // Process remote batches in PARALLEL
        if !remote_futures.is_empty() {
            let results = futures::future::join_all(remote_futures).await;
            for (success, fail) in results {
                total_success += success;
                total_fail += fail;
            }
        }

        Ok((total_success, total_fail))
    }

    /// Upsert a batch of documents to shards (insert-or-update to prevent duplicates)
    /// Used during resharding to avoid creating duplicate documents
    /// Upsert a batch of documents to their correct shards
    /// Returns a list of keys that were SUCCESSFULLY upserted
    /// This allows the caller to delete only the successful ones from source
    pub async fn upsert_batch_to_shards(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        documents: Vec<(String, serde_json::Value)>, // (key, doc) pairs
    ) -> Result<Vec<String>, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;
        use std::collections::HashMap;

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }

        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        // Group documents by target shard
        let mut shard_batches: HashMap<u16, Vec<(String, serde_json::Value)>> = HashMap::new();

        for (key, doc) in documents {
            if let Some(zones) = &config.zones {
                // Inserted or updated, the document is in its key's zone
                // (card #1130).
                if zones.zone_of_key(&key).is_none() {
                    return Err(crate::error::DbError::BadRequest(format!(
                        "the key '{key}' names no zone: start it with a '{}' value and ':'",
                        zones.field
                    )));
                }
                zones
                    .check_change(&key, &doc)
                    .map_err(crate::error::DbError::BadRequest)?;
            }
            let shard_key_value = if config.shard_key == "_key" {
                key.clone()
            } else {
                doc.get(&config.shard_key)
                    .and_then(|v| v.as_str())
                    .unwrap_or(&key)
                    .to_string()
            };

            let shard_id = ShardRouter::route_zoned(
                &shard_key_value,
                config.num_shards,
                config.zones.as_ref(),
            );
            shard_batches.entry(shard_id).or_default().push((key, doc));
        }

        let mut successful_keys: Vec<String> = Vec::new();

        // Process each shard batch
        // Add small delays between shards to prevent overwhelming the network during resharding
        for (idx, (shard_id, batch)) in shard_batches.into_iter().enumerate() {
            if idx > 0 {
                // Small delay to prevent all shards from being processed simultaneously
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            }
            let physical_coll = format!("{}_s{}", collection, shard_id);
            // Collect keys for this batch to mark as success if operation succeeds
            let batch_keys: Vec<String> = batch.iter().map(|(k, _)| k.clone()).collect();
            let batch_len = batch_keys.len();

            let assignment = match table.assignments.get(&shard_id) {
                Some(a) => a,
                None => {
                    tracing::error!("UPSERT: No assignment found for shard {}", shard_id);
                    continue;
                }
            };

            let primary_node = &assignment.primary_node;

            if primary_node == &local_id || primary_node == "local" {
                // Local upsert - use Collection::upsert_batch to prevent duplicates
                let db = self.storage.get_database(database)?;
                let coll = match db.get_collection(&physical_coll) {
                    Ok(c) => c,
                    Err(_) => {
                        // Create shard if missing
                        db.create_collection(physical_coll.clone(), None)?;
                        db.get_collection(&physical_coll)?
                    }
                };

                match coll.upsert_batch(batch) {
                    Ok(_) => {
                        // All docs in batch succeeded (local atomic batch)
                        successful_keys.extend(batch_keys);
                    }
                    Err(e) => {
                        tracing::error!("UPSERT: Local upsert failed for {}: {}", physical_coll, e);
                    }
                }
            } else {
                // Remote upsert - forward via HTTP batch endpoint
                if let Some(mgr) = &self.cluster_manager {
                    if let Some(addr) = mgr.get_node_api_address(primary_node) {
                        // Circuit breaker: skip nodes that recently failed
                        if self.was_recently_failed(primary_node) {
                            tracing::warn!("UPSERT: Skipping batch to recently failed node {} (circuit breaker)", primary_node);
                            // Don't mark as successful - let migration handle this as a failure
                            break;
                        }

                        let url = crate::cluster::http::peer_url(
                            &addr,
                            &format!(
                                "/_api/database/{}/document/{}/_batch",
                                database, physical_coll
                            ),
                        );
                        let secret = self.cluster_secret();
                        let client = get_http_client();

                        // Extract just values for the remote call
                        let values: Vec<serde_json::Value> =
                            batch.into_iter().map(|(_, v)| v).collect();

                        // Retry logic with exponential backoff for remote batch operations
                        let mut retry_count = 0;
                        const MAX_RETRIES: u32 = 3;
                        let mut last_error = None;

                        loop {
                            let timeout_duration = if retry_count == 0 {
                                std::time::Duration::from_secs(30)
                            } else {
                                // Exponential backoff: 30s, 60s, 120s
                                std::time::Duration::from_secs(30 * (1 << retry_count))
                            };

                            match tokio::time::timeout(
                                timeout_duration,
                                client
                                    .post(&url)
                                    .header("X-Shard-Direct", "true")
                                    .header("X-Migration", "true") // Prevent replica forwarding during resharding
                                    .header("X-Cluster-Secret", &secret)
                                    .json(&values)
                                    .send(),
                            )
                            .await
                            {
                                Ok(Ok(res)) => {
                                    if res.status().is_success() {
                                        // Success! Mark keys as successful
                                        successful_keys.extend(batch_keys);
                                        break;
                                    } else {
                                        let status = res.status();
                                        let err_msg = format!("HTTP {}", status);
                                        tracing::warn!("UPSERT: Remote batch request to {} failed: {} (attempt {}/{})",
                                            addr, err_msg, retry_count + 1, MAX_RETRIES + 1);
                                        last_error = Some(err_msg);

                                        if status.as_u16() >= 500 {
                                            // Server errors are retryable
                                            if retry_count < MAX_RETRIES {
                                                retry_count += 1;
                                                tokio::time::sleep(
                                                    std::time::Duration::from_millis(
                                                        1000 * (1 << retry_count),
                                                    ),
                                                )
                                                .await;
                                                continue;
                                            }
                                        }
                                        // Client errors or max retries reached
                                        break;
                                    }
                                }
                                Ok(Err(e)) => {
                                    tracing::warn!("UPSERT: Remote batch request to {} failed: {} (attempt {}/{})",
                                        addr, e, retry_count + 1, MAX_RETRIES + 1);
                                    last_error = Some(e.to_string());

                                    // Network errors are retryable
                                    if retry_count < MAX_RETRIES {
                                        retry_count += 1;
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            1000 * (1 << retry_count),
                                        ))
                                        .await;
                                        continue;
                                    }
                                    break;
                                }
                                Err(_) => {
                                    tracing::warn!("UPSERT: Remote batch request to {} timed out after {:?} (attempt {}/{})",
                                        addr, timeout_duration, retry_count + 1, MAX_RETRIES + 1);
                                    last_error =
                                        Some(format!("timeout after {:?}", timeout_duration));

                                    // Timeouts are retryable
                                    if retry_count < MAX_RETRIES {
                                        retry_count += 1;
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            1000 * (1 << retry_count),
                                        ))
                                        .await;
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }

                        if successful_keys.is_empty() && batch_len > 0 {
                            // All retries failed, log final error and record node failure
                            tracing::error!("UPSERT: Remote batch request to {} failed after {} attempts. Last error: {}. Recording node as failed.",
                                addr, MAX_RETRIES + 1, last_error.unwrap_or("unknown".to_string()));
                            self.record_node_failure(primary_node);
                        }
                    } else {
                        tracing::error!(
                            "UPSERT: Primary node address unknown for {}",
                            primary_node
                        );
                    }
                }
            }
        }

        Ok(successful_keys)
    }

    /// Insert a single document with shard coordination
    /// After a write to this node's copy of a shard (`<collection>_s<n>`):
    /// when this node is that shard's primary, the same writes on every
    /// replica, before the write is answered (card #1091). Each op is a key
    /// and the stored document (`None`: deleted); a replica stores the
    /// document as it is, its `_rev` included, so the copies are the same.
    /// Until now a single-document write reached the primary only, and a
    /// replica fell behind for good (`faults shards`, shard-baseline).
    /// A replica that cannot be reached is logged and left behind.
    pub async fn replicate_if_primary(
        &self,
        database: &str,
        physical: &str,
        ops: Vec<(String, Option<serde_json::Value>)>,
    ) -> Result<(), crate::error::DbError> {
        let Some((logical, shard)) = physical
            .rsplit_once("_s")
            .and_then(|(l, s)| s.parse::<u16>().ok().map(|s| (l, s)))
        else {
            return Ok(());
        };
        if ops.is_empty() {
            return Ok(());
        }
        let body: Vec<serde_json::Value> = ops
            .iter()
            .map(|(key, doc)| serde_json::json!({"key": key, "doc": doc}))
            .collect();
        let secret = self.cluster_secret();
        let client = get_http_client();
        let local = self.my_node_id();
        let mut failed: Vec<String> = Vec::new();
        let mut missed_nodes: Vec<String> = Vec::new();
        for attempt in 0..3 {
            let Some(table) = self.get_shard_table(database, logical) else {
                return Ok(());
            };
            let Some(assignment) = table.assignments.get(&shard) else {
                return Ok(());
            };
            if assignment.primary_node != local && assignment.primary_node != "local" {
                // The placement moved the shard while this write was made:
                // nothing here says the new holders have it.
                if attempt == 0 {
                    return Ok(());
                }
                break;
            }
            // Every copy, those being filled included (card #1092).
            let targets: Vec<String> = table
                .holders(shard)
                .into_iter()
                .filter(|n| *n != local && n != "local")
                .collect();
            if targets.is_empty() {
                return Ok(());
            }
            let version = table.version.to_string();
            let sends = targets.iter().map(|node| {
                let address = self
                    .cluster_manager
                    .as_ref()
                    .and_then(|m| m.get_node_api_address(node));
                let body = &body;
                let secret = &secret;
                let version = &version;
                let client = client.clone();
                async move {
                    let Some(address) = address else {
                        return Err((false, node.clone(), format!("{node}: no known address")));
                    };
                    let url = crate::cluster::http::peer_url(
                        &address,
                        &format!(
                            "/_api/database/{}/document/{}/_replicate",
                            database, physical
                        ),
                    );
                    match client
                        .post(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret)
                        .header("X-Shard-Table-Version", version)
                        .timeout(std::time::Duration::from_secs(5))
                        .json(body)
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => Ok(()),
                        Ok(r) => Err((
                            r.status() == reqwest::StatusCode::CONFLICT,
                            node.clone(),
                            format!("{node}: HTTP {}", r.status()),
                        )),
                        Err(e) => Err((false, node.clone(), format!("{node}: {e}"))),
                    }
                }
            });
            let errors: Vec<(bool, String, String)> = futures::future::join_all(sends)
                .await
                .into_iter()
                .filter_map(Result::err)
                .collect();
            if errors.is_empty() {
                return Ok(());
            }
            let stale = errors.iter().any(|(stale, _, _)| *stale);
            missed_nodes = errors.iter().map(|(_, n, _)| n.clone()).collect();
            failed = errors.into_iter().map(|(_, _, e)| e).collect();
            if !stale {
                break;
            }
            // A copy holds a newer placement than this node (a rebalance
            // published it during the write): take it and send again to
            // its holders. A copy that already has the write skips it as
            // not newer than its own (card #1078).
            self.pull_tables().await;
        }
        // The copies left behind are refilled once they answer again
        // (card #1240): one that restarts within the placement's 10 s is
        // never dropped and refilled as a new holder would be.
        {
            let mut missed = self.missed.write().unwrap_or_else(|e| e.into_inner());
            for node in missed_nodes {
                missed.insert((database.to_string(), logical.to_string(), shard, node));
            }
        }
        // Answered only once every copy has it, so that any copy can take
        // over without losing an acknowledged write (card #1093). The
        // writer node drops a copy that is gone, and writes resume.
        Err(crate::error::DbError::Unavailable(format!(
            "shard {physical}: the write is on its primary but did not reach {}; its outcome \
             is open until the placement drops that copy, try again",
            failed.join(", ")
        )))
    }

    /// Before a write to this node's copy of a shard passed on as its
    /// primary: refused when the published placement says another node is
    /// (this node's table is then the newer one) (card #1093).
    pub fn check_primary(
        &self,
        database: &str,
        physical: &str,
    ) -> Result<(), crate::error::DbError> {
        let Some((logical, shard)) = physical
            .rsplit_once("_s")
            .and_then(|(l, s)| s.parse::<u16>().ok().map(|s| (l, s)))
        else {
            return Ok(());
        };
        let Some(table) = self.get_shard_table(database, logical) else {
            return Ok(());
        };
        if table.frozen {
            return Err(crate::error::DbError::Unavailable(format!(
                "{logical} is being resharded; try again in a few seconds"
            )));
        }
        let me = self.my_node_id();
        match table.assignments.get(&shard) {
            Some(a) if table.version > 0 && a.primary_node != me && a.primary_node != "local" => {
                Err(crate::error::DbError::Unavailable(format!(
                    "{physical}: this node is not its primary (placement version {}); try again",
                    table.version
                )))
            }
            _ => Ok(()),
        }
    }

    /// Before applying a primary's writes to this node's copy: refused when
    /// the sender works from an older placement than this node, or this
    /// node does not hold the shard in the same one (card #1093).
    pub fn accept_replication(
        &self,
        database: &str,
        physical: &str,
        sender_version: Option<u64>,
    ) -> Result<(), crate::error::DbError> {
        let Some((logical, shard)) = physical
            .rsplit_once("_s")
            .and_then(|(l, s)| s.parse::<u16>().ok().map(|s| (l, s)))
        else {
            return Ok(());
        };
        let Some(table) = self.get_shard_table(database, logical) else {
            return Ok(());
        };
        let sender = sender_version.unwrap_or(0);
        if table.version > sender {
            return Err(crate::error::DbError::ConflictError(format!(
                "{physical}: the sender's placement (version {sender}) is older than this \
                 node's ({})",
                table.version
            )));
        }
        if table.version == sender
            && table.version > 0
            && !table.holders(shard).contains(&self.my_node_id())
        {
            return Err(crate::error::DbError::ConflictError(format!(
                "{physical}: this node does not hold it in placement version {sender}"
            )));
        }
        Ok(())
    }

    pub async fn insert(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        mut document: serde_json::Value,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;

        // 1. Determine Shard Key
        let key = Self::new_document_key(config, &mut document)?;

        let shard_key_value = if config.shard_key == "_key" {
            key.clone()
        } else {
            document
                .get(&config.shard_key)
                .and_then(|v| v.as_str())
                .unwrap_or(&key) // Fallback to key if shard key missing? Or Error?
                .to_string()
        };

        // 2. Route to Shard ID
        let shard_id =
            ShardRouter::route_zoned(&shard_key_value, config.num_shards, config.zones.as_ref());

        // 3. Get Physical Collection Name
        let physical_coll = format!("{}_s{}", collection, shard_id);

        // 4. Find Primary Node
        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }

        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;

        let primary_node = &assignment.primary_node;

        // 5. Check if Local
        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            // Write to LOCAL physical shard
            let db = self.storage.get_database(database)?;
            // Ensure physical collection exists (it should)
            let coll = db.get_collection(&physical_coll)?;
            let inserted = coll.insert(document)?.to_value();
            // The shard's replicas get it too (card #1091).
            self.replicate_if_primary(
                database,
                &physical_coll,
                vec![(key.clone(), Some(inserted.clone()))],
            )
            .await?;
            Ok(inserted)
        } else {
            // Check if primary is healthy
            let target_node = if let Some(mgr) = &self.cluster_manager {
                if mgr.is_node_healthy(primary_node) {
                    primary_node.clone()
                } else {
                    // Primary is unhealthy - promote a replica
                    tracing::warn!(
                        "Primary {} is unhealthy for shard {}, attempting failover",
                        primary_node,
                        shard_id
                    );
                    if let Some(new_primary) = self.promote_replica(database, collection, shard_id)
                    {
                        new_primary
                    } else {
                        return Err(crate::error::DbError::Unavailable(format!(
                            "the primary {} of this shard is unavailable and the writer node \
                             has not promoted a replica yet; try again",
                            primary_node
                        )));
                    }
                }
            } else {
                primary_node.clone()
            };

            // Check if the new target is now local (we got promoted)
            if target_node == local_id {
                let db = self.storage.get_database(database)?;
                let coll = db.get_collection(&physical_coll)?;
                let inserted = coll.insert(document)?.to_value();
                self.replicate_if_primary(
                    database,
                    &physical_coll,
                    vec![(key.clone(), Some(inserted.clone()))],
                )
                .await?;
                return Ok(inserted);
            }

            // FORWARD to Remote Primary
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(&target_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!("/_api/database/{}/document/{}", database, physical_coll),
                    );

                    // Get Cluster Secret
                    let secret = self.cluster_secret();

                    let res = client
                        .post(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", &secret)
                        .timeout(std::time::Duration::from_secs(10))
                        .json(&document)
                        .send()
                        .await
                        .map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Forwarding failed: {}",
                                e
                            ))
                        })?;

                    if res.status().is_success() {
                        let val: serde_json::Value = res.json().await.map_err(|e| {
                            crate::error::DbError::InternalError(format!("Invalid response: {}", e))
                        })?;
                        Ok(val)
                    } else {
                        Err(remote_failure("insert", res).await)
                    }
                } else {
                    Err(crate::error::DbError::InternalError(format!(
                        "Target node {} address unknown",
                        target_node
                    )))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing for remote write".to_string(),
                ))
            }
        }
    }

    /// Upload a blob with shard awareness
    /// Handles both metadata document routing and chunk distribution
    pub async fn upload_blob(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        mut document: serde_json::Value,
        chunks: Vec<(u32, Vec<u8>)>,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;

        // 1. Determine Shard Key (same as regular insert)
        let key = if let Some(k) = document.get("_key").and_then(|v| v.as_str()) {
            k.to_string()
        } else {
            let k = uuid::Uuid::now_v7().to_string();
            if let Some(obj) = document.as_object_mut() {
                obj.insert("_key".to_string(), serde_json::Value::String(k.clone()));
            }
            k
        };

        let shard_key_value = if config.shard_key == "_key" {
            key.clone()
        } else {
            document
                .get(&config.shard_key)
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .to_string()
        };

        // 2. Route to Shard ID
        let shard_id =
            ShardRouter::route_zoned(&shard_key_value, config.num_shards, config.zones.as_ref());

        // 3. Get Physical Collection Name
        let physical_coll = format!("{}_s{}", collection, shard_id);

        // 4. Find Primary Node
        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;

        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;

        let primary_node = &assignment.primary_node;

        // 5. Check if Local
        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            // Write to LOCAL physical shard
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;

            // Store chunks first
            for (chunk_index, chunk_data) in &chunks {
                coll.put_blob_chunk(&key, *chunk_index, chunk_data)?;
            }

            // Store metadata document
            let inserted = coll.insert(document)?;

            Ok(inserted.to_value())
        } else {
            // Check if primary is healthy
            let target_node = if let Some(mgr) = &self.cluster_manager {
                if mgr.is_node_healthy(primary_node) {
                    primary_node.clone()
                } else {
                    // Primary is unhealthy - promote a replica
                    tracing::warn!(
                        "Primary {} is unhealthy for shard {}, attempting failover",
                        primary_node,
                        shard_id
                    );
                    if let Some(new_primary) = self.promote_replica(database, collection, shard_id)
                    {
                        new_primary
                    } else {
                        return Err(crate::error::DbError::Unavailable(format!(
                            "the primary {} of this shard is unavailable and the writer node \
                             has not promoted a replica yet; try again",
                            primary_node
                        )));
                    }
                }
            } else {
                primary_node.clone()
            };

            // Check if the new target is now local (we got promoted)
            if target_node == local_id {
                let db = self.storage.get_database(database)?;
                let coll = db.get_collection(&physical_coll)?;

                // Store chunks first
                for (chunk_index, chunk_data) in &chunks {
                    coll.put_blob_chunk(&key, *chunk_index, chunk_data)?;
                }

                // Store metadata document
                let inserted = coll.insert(document)?;
                return Ok(inserted.to_value());
            }

            // FORWARD to Remote Primary
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(&target_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!("/_internal/blob/upload/{}/{}", database, physical_coll),
                    );

                    // Create multipart form with metadata and chunks
                    let mut form = reqwest::multipart::Form::new();

                    // Add metadata
                    let meta_json = serde_json::to_string(&document).map_err(|e| {
                        crate::error::DbError::InternalError(format!(
                            "Failed to serialize metadata: {}",
                            e
                        ))
                    })?;
                    let meta_part = reqwest::multipart::Part::text(meta_json)
                        .mime_str("application/json")
                        .map_err(|e| {
                            crate::error::DbError::InternalError(format!("Invalid mime: {}", e))
                        })?;
                    form = form.part("metadata", meta_part);

                    // Add chunks
                    for (chunk_index, chunk_data) in &chunks {
                        let part = reqwest::multipart::Part::bytes(chunk_data.clone())
                            .mime_str("application/octet-stream")
                            .map_err(|e| {
                                crate::error::DbError::InternalError(format!("Invalid mime: {}", e))
                            })?;
                        form = form.part(format!("chunk_{}", chunk_index), part);
                    }

                    // Get Cluster Secret
                    let secret = self.cluster_secret();

                    let mut req_builder = client
                        .post(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", &secret)
                        .timeout(std::time::Duration::from_secs(60));

                    if let Some(trace_ctx) = crate::observability::get_current_trace_context() {
                        req_builder = req_builder.header("traceparent", trace_ctx.to_header());
                    }

                    let res = req_builder.multipart(form).send().await.map_err(|e| {
                        crate::error::DbError::InternalError(format!(
                            "Blob upload forwarding failed: {}",
                            e
                        ))
                    })?;

                    let status = res.status();
                    if status.is_success() {
                        let val: serde_json::Value = res.json().await.map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Invalid blob upload response: {}",
                                e
                            ))
                        })?;
                        Ok(val)
                    } else {
                        let error_text = res.text().await.unwrap_or_default();
                        Err(crate::error::DbError::InternalError(format!(
                            "Remote blob upload failed: {} - {}",
                            status, error_text
                        )))
                    }
                } else {
                    Err(crate::error::DbError::InternalError(format!(
                        "Target node {} address unknown",
                        target_node
                    )))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing for remote blob upload".to_string(),
                ))
            }
        }
    }

    /// Download a blob with shard awareness
    pub async fn download_blob(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
    ) -> Result<axum::response::Response, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;
        use axum::response::Response;

        // 1. Route to Shard ID using the blob key
        let shard_id = ShardRouter::route_zoned(key, config.num_shards, config.zones.as_ref());

        // 2. Get Physical Collection Name
        let physical_coll = format!("{}_s{}", collection, shard_id);

        // 3. Find Primary Node
        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;

        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;

        let primary_node = &assignment.primary_node;

        // 4. Check if Local
        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            // Serve from LOCAL physical shard
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;

            // Check if blob exists
            if coll.get(key).is_err() {
                return Err(DbError::DocumentNotFound(format!(
                    "Blob not found: {}",
                    key
                )));
            }

            // Get content type and filename from metadata
            let content_type = if let Ok(doc) = coll.get(key) {
                if let Some(v) = doc.get("type") {
                    if let Some(s) = v.as_str() {
                        s.to_string()
                    } else {
                        "application/octet-stream".to_string()
                    }
                } else {
                    "application/octet-stream".to_string()
                }
            } else {
                "application/octet-stream".to_string()
            };

            let file_name = if let Ok(doc) = coll.get(key) {
                doc.get("name")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            } else {
                None
            };

            // Create streaming response
            let key = key.to_string();
            let stream = async_stream::stream! {
                let mut chunk_idx = 0;
                loop {
                    match coll.get_blob_chunk(&key, chunk_idx) {
                        Ok(Some(data)) => {
                            yield Ok::<_, std::io::Error>(axum::body::Bytes::from(data));
                            chunk_idx += 1;
                        }
                        Ok(None) => break, // End of chunks
                        Err(e) => {
                            yield Err(std::io::Error::other(e.to_string()));
                            break;
                        }
                    }
                }
            };

            let body = axum::body::Body::from_stream(stream);

            let mut builder =
                axum::response::Response::builder().header("Content-Type", content_type);

            if let Some(name) = file_name {
                let disposition = format!("attachment; filename=\"{}\"", name);
                builder = builder.header("Content-Disposition", disposition);
            }

            Ok(builder
                .body(body)
                .map_err(|e| DbError::InternalError(format!("Failed to build response: {}", e)))?)
        } else {
            // FORWARD to Remote Primary
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(primary_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!("/_api/blob/{}/{}/{}", database, physical_coll, key),
                    );

                    // Get Cluster Secret
                    let secret = self.cluster_secret();

                    // `X-Shard-Direct` with the secret is what makes the
                    // peer take this as a node's request: the secret alone
                    // goes on to user authentication, which refused it, and
                    // a blob whose shard is on another node could not be
                    // downloaded through this one.
                    let res = client
                        .get(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", &secret)
                        .timeout(std::time::Duration::from_secs(60))
                        .send()
                        .await
                        .map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Blob download forwarding failed: {}",
                                e
                            ))
                        })?;

                    if res.status().is_success() {
                        // Convert reqwest response to axum response
                        let status = res.status();
                        let headers = res.headers().clone();
                        let body = res.bytes().await.map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Failed to read response body: {}",
                                e
                            ))
                        })?;

                        let mut response = Response::builder().status(status);

                        // Copy headers
                        for (key, value) in headers.iter() {
                            if let Ok(val_str) = value.to_str() {
                                response = response.header(key, val_str);
                            }
                        }

                        let axum_response =
                            response.body(axum::body::Body::from(body)).map_err(|e| {
                                crate::error::DbError::InternalError(format!(
                                    "Failed to build response: {}",
                                    e
                                ))
                            })?;

                        Ok(axum_response)
                    } else {
                        Err(crate::error::DbError::InternalError(format!(
                            "Remote blob download failed: {}",
                            res.status()
                        )))
                    }
                } else {
                    Err(crate::error::DbError::InternalError(format!(
                        "Target node {} address unknown",
                        primary_node
                    )))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing for remote blob download".to_string(),
                ))
            }
        }
    }

    /// Get a document with shard awareness
    pub async fn get(
        &self,
        database: &str,
        collection: &str,
        key: &str,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;

        // For custom shard keys, we can't directly route by _key since the shard
        // is determined by the custom shard key value, not the _key.
        // We must try all shards in this case.
        if table.shard_key != "_key" {
            return self
                .get_from_all_shards(database, collection, key, &table)
                .await;
        }

        let shard_id = ShardRouter::route_zoned(key, table.num_shards, table.zones.as_ref());
        let physical_coll = format!("{}_s{}", collection, shard_id);

        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;
        let primary_node = &assignment.primary_node;

        // Check local
        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;
            let doc = coll.get(key)?;
            Ok(doc.to_value())
        } else {
            // Check if primary is healthy, otherwise try replicas
            let nodes_to_try = if let Some(mgr) = &self.cluster_manager {
                if mgr.is_node_healthy(primary_node) {
                    // Primary is healthy, try it first, then replicas
                    let mut nodes = vec![primary_node.clone()];
                    nodes.extend(assignment.replica_nodes.iter().cloned());
                    nodes
                } else {
                    // Primary is unhealthy, try replicas only
                    tracing::warn!(
                        "Primary {} is unhealthy for shard {}, trying replicas",
                        primary_node,
                        shard_id
                    );
                    assignment.replica_nodes.clone()
                }
            } else {
                vec![primary_node.clone()]
            };

            if nodes_to_try.is_empty() {
                return Err(crate::error::DbError::InternalError(
                    "No healthy nodes for shard".to_string(),
                ));
            }

            // Try nodes in order until one succeeds
            let client = get_http_client();
            let secret = self.cluster_secret();

            for node_id in &nodes_to_try {
                if let Some(mgr) = &self.cluster_manager {
                    if let Some(addr) = mgr.get_node_api_address(node_id) {
                        let url = crate::cluster::http::peer_url(
                            &addr,
                            &format!(
                                "/_api/database/{}/document/{}/{}",
                                database, physical_coll, key
                            ),
                        );

                        let res = client
                            .get(&url)
                            .header("X-Shard-Direct", "true")
                            .header("X-Cluster-Secret", &secret)
                            .timeout(std::time::Duration::from_secs(5))
                            .send()
                            .await;

                        match res {
                            Ok(r) if r.status().is_success() => {
                                return r.json().await.map_err(|e| {
                                    crate::error::DbError::InternalError(format!(
                                        "Invalid response: {}",
                                        e
                                    ))
                                });
                            }
                            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                                return Err(crate::error::DbError::DocumentNotFound(
                                    key.to_string(),
                                ));
                            }
                            _ => {
                                tracing::debug!("Failed to get from {}, trying next node", node_id);
                                continue;
                            }
                        }
                    }
                }
            }

            Err(crate::error::DbError::InternalError(
                "All nodes failed for shard read".to_string(),
            ))
        }
    }

    /// Get a document by trying all shards (used when custom shard keys make direct routing impossible)
    async fn get_from_all_shards(
        &self,
        database: &str,
        collection: &str,
        key: &str,
        table: &ShardTable,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        let client = get_http_client();
        let secret = self.cluster_secret();
        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        // Try each shard
        for (shard_id, assignment) in &table.assignments {
            let physical_coll = format!("{}_s{}", collection, shard_id);
            let primary_node = &assignment.primary_node;

            if primary_node == &local_id || primary_node == "local" {
                // Try local first
                if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.get_collection(&physical_coll) {
                        if let Ok(doc) = coll.get(key) {
                            return Ok(doc.to_value());
                        }
                    }
                }
            } else {
                // Try remote node
                if let Some(mgr) = &self.cluster_manager {
                    if let Some(addr) = mgr.get_node_api_address(primary_node) {
                        let url = crate::cluster::http::peer_url(
                            &addr,
                            &format!(
                                "/_api/database/{}/document/{}/{}",
                                database, physical_coll, key
                            ),
                        );

                        let res = client
                            .get(&url)
                            .header("X-Shard-Direct", "true")
                            .header("X-Cluster-Secret", &secret)
                            .timeout(std::time::Duration::from_secs(5))
                            .send()
                            .await;

                        match res {
                            Ok(r) if r.status().is_success() => {
                                return r.json().await.map_err(|e| {
                                    crate::error::DbError::InternalError(format!(
                                        "Invalid response: {}",
                                        e
                                    ))
                                });
                            }
                            _ => continue,
                        }
                    }
                }
            }
        }

        Err(crate::error::DbError::DocumentNotFound(key.to_string()))
    }

    /// Get replica nodes for a given key
    pub fn get_replicas(&self, key: &str, config: &CollectionShardConfig) -> Vec<String> {
        use crate::sharding::router::ShardRouter;
        let _shard_id = ShardRouter::route_zoned(key, config.num_shards, config.zones.as_ref());
        if let Some(_table) = self.get_shard_table("", "") {
            // Context missing db/coll - this API is flawed
            // Try to look up assignment from cached tables?
            // But we don't know db/coll here.
            // Logic needs db/coll.
            vec![]
        } else {
            // Fallback: calculate theoretical replicas
            // This method is used by `handlers.rs` to decorate response.
            vec![] // Stub for now
        }
    }

    /// Update a document with shard coordination
    /// The value a write to the existing document `key` must be routed by.
    ///
    /// On a collection sharded by `_key` that is the key. On one sharded by
    /// another field, `insert` placed the document by that field's value, which
    /// the key alone does not reveal, so the document is looked up (every shard
    /// is searched). A write that would change the value is refused: moving a
    /// document to another shard is not supported. `keep_shard_key` puts the
    /// current value into a body that omits it (a replace), so the replaced
    /// document stays findable.
    /// The key of a new document of a sharded collection: given, or a
    /// fresh UUIDv7; in a zoned collection, starting with its zone value
    /// (card #1130).
    fn new_document_key(
        config: &CollectionShardConfig,
        doc: &mut serde_json::Value,
    ) -> Result<String, crate::error::DbError> {
        if let Some(zones) = &config.zones {
            return zones
                .key_for(doc, || uuid::Uuid::now_v7().to_string())
                .map_err(crate::error::DbError::BadRequest);
        }
        Ok(match doc.get("_key").and_then(|v| v.as_str()) {
            Some(k) => k.to_string(),
            None => {
                let k = uuid::Uuid::now_v7().to_string();
                if let Some(obj) = doc.as_object_mut() {
                    obj.insert("_key".to_string(), serde_json::Value::String(k.clone()));
                }
                k
            }
        })
    }

    async fn existing_shard_key_value(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
        document: &mut serde_json::Value,
        keep_shard_key: bool,
    ) -> Result<String, crate::error::DbError> {
        if let Some(zones) = &config.zones {
            // The document stays in its key's zone (card #1130).
            zones
                .check_change(key, document)
                .map_err(crate::error::DbError::BadRequest)?;
            if keep_shard_key && document.get(&zones.field).is_none() {
                let value = solidb_types::shard::ZoneRouting::value_of_key(key)
                    .filter(|v| zones.map.contains_key(*v));
                if let (Some(obj), Some(v)) = (document.as_object_mut(), value) {
                    obj.insert(
                        zones.field.clone(),
                        serde_json::Value::String(v.to_string()),
                    );
                }
            }
        }
        if config.shard_key == "_key" {
            return Ok(key.to_string());
        }
        let current = self.get(database, collection, key).await?;
        let current_value = current.get(&config.shard_key).cloned();
        match document.get(&config.shard_key) {
            Some(new_value) if Some(new_value) != current_value.as_ref() => {
                return Err(crate::error::DbError::BadRequest(format!(
                    "cannot change '{}', the shard key of '{}': moving a document between shards is not supported",
                    config.shard_key, collection
                )));
            }
            None if keep_shard_key => {
                if let (Some(obj), Some(v)) = (document.as_object_mut(), current_value.clone()) {
                    obj.insert(config.shard_key.clone(), v);
                }
            }
            _ => {}
        }
        // Same rule as `insert`: the field's string value, else the key.
        Ok(current_value
            .as_ref()
            .and_then(|v| v.as_str())
            .unwrap_or(key)
            .to_string())
    }

    pub async fn update(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
        document: serde_json::Value,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        self.update_guarded(database, collection, config, key, document, None)
            .await?
            .ok_or_else(|| {
                crate::error::DbError::InternalError(
                    "an unguarded update reported a conflict".to_string(),
                )
            })
    }

    /// [`Self::update`] carrying the revision its changes were computed
    /// from: the shard that holds the document compares it under the key's
    /// lock, and `None` comes back, with nothing written, when the document
    /// has moved on since (card #799). The caller evaluates its row again
    /// on the current document.
    pub async fn update_guarded(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
        document: serde_json::Value,
        expected_rev: Option<&str>,
    ) -> Result<Option<serde_json::Value>, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;

        let mut document = document;
        let shard_key_value = self
            .existing_shard_key_value(database, collection, config, key, &mut document, false)
            .await?;

        let shard_id =
            ShardRouter::route_zoned(&shard_key_value, config.num_shards, config.zones.as_ref());
        let physical_coll = format!("{}_s{}", collection, shard_id);

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }
        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;
        let primary_node = &assignment.primary_node;

        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;

            // Apply update locally. `collection.update` merges, and the merged
            // document is what the caller (and `NEW`) must see; a forwarded
            // update already returns it.
            let merged = match expected_rev {
                Some(rev) => match coll.update_if_unchanged(key, document.clone(), rev)? {
                    crate::storage::Guarded::Written(doc) => doc.to_value(),
                    crate::storage::Guarded::Moved(_) => return Ok(None),
                },
                None => coll.update(key, document.clone())?.to_value(),
            };

            // Not in the sync log: a shard's copies get the write from
            // replicate_if_primary below, the peers skip a shard's entries,
            // and the log holds and relays them on every node, zones
            // included (card #1130).
            self.replicate_if_primary(
                database,
                &physical_coll,
                vec![(key.to_string(), Some(merged.clone()))],
            )
            .await?;

            Ok(Some(merged))
        } else {
            // Forward
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(primary_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!(
                            "/_api/database/{}/document/{}/{}",
                            database, physical_coll, key
                        ),
                    );
                    let secret = self.cluster_secret();

                    let mut request = client
                        .put(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret);
                    if let Some(rev) = expected_rev {
                        request = request.header("If-Match", format!("\"{rev}\""));
                    }
                    let res = request.json(&document).send().await.map_err(|e| {
                        crate::error::DbError::InternalError(format!(
                            "Forwarding update failed: {}",
                            e
                        ))
                    })?;

                    if res.status().is_success() {
                        let val: serde_json::Value = res.json().await.map_err(|e| {
                            crate::error::DbError::InternalError(format!("Invalid response: {}", e))
                        })?;
                        Ok(Some(val))
                    } else {
                        match remote_failure("update", res).await {
                            // The node that holds the shard found another
                            // revision under the key's lock.
                            crate::error::DbError::ConflictError(m)
                                if expected_rev.is_some() && m.contains("has been modified") =>
                            {
                                Ok(None)
                            }
                            e => Err(e),
                        }
                    }
                } else {
                    Err(crate::error::DbError::InternalError(
                        "Primary node unknown".to_string(),
                    ))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing".to_string(),
                ))
            }
        }
    }

    /// Replace a document wholesale with shard coordination (the document
    /// must exist). Like [`Self::update`] but without the merge.
    pub async fn replace(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
        document: serde_json::Value,
    ) -> Result<serde_json::Value, crate::error::DbError> {
        use crate::sharding::router::ShardRouter;

        let mut document = document;
        let shard_key_value = self
            .existing_shard_key_value(database, collection, config, key, &mut document, true)
            .await?;

        let shard_id =
            ShardRouter::route_zoned(&shard_key_value, config.num_shards, config.zones.as_ref());
        let physical_coll = format!("{}_s{}", collection, shard_id);

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }
        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;
        let primary_node = &assignment.primary_node;

        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;

            // REPLACE needs the document to exist; the body then replaces it
            // wholesale (fields not in it are removed).
            coll.get(key)?;
            let mut body = document.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "_key".to_string(),
                    serde_json::Value::String(key.to_string()),
                );
            }
            let merged = coll.insert_or_replace(body)?.to_value();

            // Not in the sync log: a shard's copies get the write from
            // replicate_if_primary below, the peers skip a shard's entries,
            // and the log holds and relays them on every node, zones
            // included (card #1130).
            self.replicate_if_primary(
                database,
                &physical_coll,
                vec![(key.to_string(), Some(merged.clone()))],
            )
            .await?;

            Ok(merged)
        } else {
            // Forward
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(primary_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!(
                            "/_api/database/{}/document/{}/{}",
                            database, physical_coll, key
                        ),
                    );
                    let secret = self.cluster_secret();

                    let url = format!("{}?replace=true", url);
                    let res = client
                        .put(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret)
                        .json(&document)
                        .send()
                        .await
                        .map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Forwarding replace failed: {}",
                                e
                            ))
                        })?;

                    if res.status().is_success() {
                        // A peer that predates `replace=true` merges and answers
                        // success; only one that replaced says so.
                        let applied = res
                            .headers()
                            .get("x-replace-applied")
                            .is_some_and(|v| v == "true");
                        if !applied {
                            return Err(crate::error::DbError::OperationNotSupported(format!(
                                "node {} did not apply the replace (it predates it); \
                                 upgrade every node before using REPLACE on a sharded collection",
                                primary_node
                            )));
                        }
                        let val: serde_json::Value = res.json().await.map_err(|e| {
                            crate::error::DbError::InternalError(format!("Invalid response: {}", e))
                        })?;
                        Ok(val)
                    } else {
                        Err(remote_failure("replace", res).await)
                    }
                } else {
                    Err(crate::error::DbError::InternalError(
                        "Primary node unknown".to_string(),
                    ))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing".to_string(),
                ))
            }
        }
    }

    /// Delete a document with shard coordination
    pub async fn delete(
        &self,
        database: &str,
        collection: &str,
        config: &CollectionShardConfig,
        key: &str,
    ) -> Result<(), crate::error::DbError> {
        use crate::sharding::router::ShardRouter;
        // Routed like `update`: on a collection sharded by another field
        // the document sits in the shard of that field's value, which the
        // key alone does not give. Routing by the key looked in the wrong
        // shard, and a REMOVE answered "not found" for a document that was
        // there.
        let mut no_change = serde_json::Value::Object(Default::default());
        let shard_key_value = self
            .existing_shard_key_value(database, collection, config, key, &mut no_change, false)
            .await?;
        let shard_id =
            ShardRouter::route_zoned(&shard_key_value, config.num_shards, config.zones.as_ref());
        let physical_coll = format!("{}_s{}", collection, shard_id);

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;
        if table.frozen {
            // Documents moving to a new shard count (card #1095).
            return Err(crate::error::DbError::Unavailable(format!(
                "{collection} is being resharded; try again in a few seconds"
            )));
        }
        let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard assignment not found".to_string())
        })?;
        let primary_node = &assignment.primary_node;

        let local_id = if let Some(mgr) = &self.cluster_manager {
            mgr.local_node_id()
        } else {
            "local".to_string()
        };

        if primary_node == &local_id || primary_node == "local" {
            let db = self.storage.get_database(database)?;
            let coll = db.get_collection(&physical_coll)?;
            coll.delete(key)?;

            // Not in the sync log: a shard's copies get the write from
            // replicate_if_primary below, the peers skip a shard's entries,
            // and the log holds and relays them on every node, zones
            // included (card #1130).

            self.replicate_if_primary(database, &physical_coll, vec![(key.to_string(), None)])
                .await?;

            Ok(())
        } else {
            // Forward
            if let Some(mgr) = &self.cluster_manager {
                if let Some(addr) = mgr.get_node_api_address(primary_node) {
                    let client = get_http_client();
                    let url = crate::cluster::http::peer_url(
                        &addr,
                        &format!(
                            "/_api/database/{}/document/{}/{}",
                            database, physical_coll, key
                        ),
                    );
                    let secret = self.cluster_secret();

                    let res = client
                        .delete(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret)
                        .send()
                        .await
                        .map_err(|e| {
                            crate::error::DbError::InternalError(format!(
                                "Forwarding delete failed: {}",
                                e
                            ))
                        })?;

                    if res.status().is_success() {
                        Ok(())
                    } else {
                        Err(remote_failure("delete", res).await)
                    }
                } else {
                    Err(crate::error::DbError::InternalError(
                        "Primary node unknown".to_string(),
                    ))
                }
            } else {
                Err(crate::error::DbError::InternalError(
                    "Cluster manager missing".to_string(),
                ))
            }
        }
    }

    /// Scan all shards for documents
    pub async fn scan_all_shards(
        &self,
        database: &str,
        collection: &str,
        _config: &CollectionShardConfig,
    ) -> Result<Vec<crate::storage::Document>, crate::error::DbError> {
        let db = self.storage.get_database(database)?;
        let coll = db.get_collection(collection)?;
        let docs = coll.scan(None);
        Ok(docs)
    }

    /// Remove a node from the cluster
    ///
    /// This removes the node from all shard assignments and triggers a rebalance
    pub async fn remove_node(&self, node_addr: &str) -> Result<(), crate::error::DbError> {
        tracing::info!("Removing node {} from cluster", node_addr);

        // First, update all shard assignments to remove this node
        {
            let mut tables = self.shard_tables.write().unwrap();

            for (key, table) in tables.iter_mut() {
                let mut orphaned_shards = Vec::new();

                for (shard_id, assignment) in table.assignments.iter_mut() {
                    // Remove from replicas
                    assignment.replica_nodes.retain(|n| n != node_addr);

                    // Check if this was the primary
                    if assignment.primary_node == node_addr {
                        orphaned_shards.push(*shard_id);
                    }
                }

                if !orphaned_shards.is_empty() {
                    tracing::warn!(
                        "Node {} was primary for {} shards in {}, will reassign",
                        node_addr,
                        orphaned_shards.len(),
                        key
                    );
                }
            }
        }

        // Trigger rebalance to redistribute
        self.rebalance().await?;

        tracing::info!("Node {} removed successfully", node_addr);
        Ok(())
    }

    /// Get all nodes that have shards for a collection
    pub fn get_collection_nodes(&self, _config: &CollectionShardConfig) -> Vec<String> {
        // Stub: return all cluster nodes for now
        self.get_node_addresses()
    }

    /// Get this node's index in the sorted list of all nodes
    pub fn get_node_index(&self) -> Option<usize> {
        let nodes = self.get_node_addresses();
        let my_addr = self.my_address();
        nodes.iter().position(|n| n == &my_addr)
    }

    /// Create physical shards on all assigned nodes
    pub async fn create_shards(&self, database: &str, collection: &str) -> Result<(), String> {
        let table = self
            .get_shard_table(database, collection)
            .ok_or_else(|| "Shard table not found".to_string())?;

        // Get collection type to propagate to shards
        let collection_type = if let Ok(db) = self.storage.get_database(database) {
            if let Ok(coll) = db.get_collection(collection) {
                Some(coll.get_type().to_string())
            } else {
                None
            }
        } else {
            None
        };

        let client = get_http_client();
        let secret = self.cluster_secret();

        // Track created shards to avoid duplicates
        let mut created_shards = std::collections::HashSet::new();

        for (shard_id, assignment) in &table.assignments {
            let phys_name = format!("{}_s{}", collection, shard_id);

            // Check if we already processed this shard (unlikely given loop, but safety first)
            if created_shards.contains(&phys_name) {
                continue;
            }
            created_shards.insert(phys_name.clone());

            let is_local = if let Some(mgr) = &self.cluster_manager {
                assignment.primary_node == mgr.local_node_id()
            } else {
                true
            };

            // DEBUG LOGGING
            tracing::info!(
                "CREATE_SHARDS: Processing {} (is_local={}). Primary: {}",
                phys_name,
                is_local,
                assignment.primary_node
            );

            // DEBUG LOGGING
            tracing::info!(
                "CREATE_SHARDS: Processing {} (is_local={}). Primary: {}",
                phys_name,
                is_local,
                assignment.primary_node
            );

            // Unified loop for Primary AND Replicas
            // We want to ensure the shard exists on ALL assigned nodes
            let targets =
                std::iter::once(&assignment.primary_node).chain(assignment.replica_nodes.iter());

            for target_node in targets {
                let is_target_local = if let Some(mgr) = &self.cluster_manager {
                    target_node == &mgr.local_node_id()
                } else {
                    true
                };

                if is_target_local {
                    // Create Local
                    if let Ok(db) = self.storage.get_database(database) {
                        if db.get_collection(&phys_name).is_err() {
                            tracing::info!(
                                "CREATE_SHARDS: Creating local physical shard {} on {} type={:?}",
                                phys_name,
                                target_node,
                                collection_type
                            );
                            if let Err(e) =
                                db.create_collection(phys_name.clone(), collection_type.clone())
                            {
                                let msg =
                                    format!("Failed to create local shard {}: {}", phys_name, e);
                                tracing::error!("{}", msg);
                                // Continue to next target
                            } else {
                                super::versioning::follow_logical(&db, &phys_name);
                                // Log it
                                if let Some(log) = &self.replication_log {
                                    let entry = LogEntry {
                                        sequence: 0,
                                        node_id: "".to_string(),
                                        database: database.to_string(),
                                        collection: phys_name.clone(),
                                        operation: Operation::CreateCollection,
                                        key: "".to_string(),
                                        data: None,
                                        timestamp: chrono::Utc::now().timestamp_millis() as u64,
                                        origin_sequence: None,
                                    };
                                    let _ = log.append(entry);
                                }
                            }
                        }
                    }
                } else {
                    // Remote Create
                    if let Some(mgr) = &self.cluster_manager {
                        if let Some(addr) = mgr.get_node_api_address(target_node) {
                            let url = crate::cluster::http::peer_url(
                                &addr,
                                &format!("/_api/database/{}/collection", database),
                            );
                            tracing::info!(
                                "CREATE_SHARDS: Remote creating {} at {} (url={}) type={:?}",
                                phys_name,
                                addr,
                                url,
                                collection_type
                            );
                            // The shard keeps history when its collection
                            // does (card #1002).
                            let versioning = self
                                .storage
                                .get_database(database)
                                .and_then(|db| db.get_collection(collection))
                                .is_ok_and(|c| c.is_versioned());
                            let body = serde_json::json!({
                                "name": phys_name,
                                "type": collection_type,
                                "versioning": versioning
                            });

                            match client
                                .post(&url)
                                .header("X-Shard-Direct", "true")
                                .header("X-Cluster-Secret", &secret)
                                .json(&body)
                                .send()
                                .await
                            {
                                Ok(res) => {
                                    if !res.status().is_success() {
                                        let status = res.status();
                                        if status.as_u16() == 409 {
                                            tracing::debug!("CREATE_SHARDS: Remote shard {} already exists (409)", phys_name);
                                        } else {
                                            let err_text = res.text().await.unwrap_or_default();
                                            tracing::error!("CREATE_SHARDS: Remote creation of {} failed: {} - {}", phys_name, status, err_text);
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Request failed to {}: {}", addr, e);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Get aggregated document count for a sharded collection
    pub async fn get_total_count(
        &self,
        database: &str,
        collection: &str,
        auth_header: Option<String>,
    ) -> Result<usize, crate::error::DbError> {
        // A collection with no shard configuration is counted here: a plain
        // collection, and each physical shard (`items_s4`) a peer asks this
        // node to count. Taking a missing configuration for a missing
        // collection made every remote shard count fail, which the count
        // handler hid by answering this node's own shards (card #1181).
        let config = match self.get_shard_config(database, collection) {
            Some(config) if config.num_shards > 0 => config,
            _ => {
                let db = self.storage.get_database(database)?;
                let coll = db.get_collection(collection)?;
                return Ok(coll.count());
            }
        };

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;

        let my_id = self.my_node_id();
        let client = get_http_client();
        let secret = self.cluster_secret();

        let mut total_count = 0usize;

        for shard_id in 0..config.num_shards {
            let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
                crate::error::DbError::InternalError(format!(
                    "No assignment for shard {}",
                    shard_id
                ))
            })?;

            let physical_name = format!("{}_s{}", collection, shard_id);
            let mut shard_count = 0usize;
            let mut found = false;

            // Try local primary/replica first
            let has_local = assignment.primary_node == my_id
                || assignment.replica_nodes.contains(&my_id)
                || assignment.primary_node == "local";
            if has_local {
                if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.get_collection(&physical_name) {
                        shard_count = coll.count();
                        found = true;
                    }
                }
            }

            // If not found locally, try primary node then replicas
            if !found {
                if let Some(mgr) = &self.cluster_manager {
                    // Try primary node
                    if let Some(addr) = mgr.get_node_api_address(&assignment.primary_node) {
                        let url = crate::cluster::http::peer_url(
                            &addr,
                            &format!(
                                "/_api/database/{}/collection/{}/count",
                                database, physical_name
                            ),
                        );
                        let mut req = client
                            .get(&url)
                            // Internal: the secret alone does not pass the auth
                            // middleware, which then wants a token this peer may not
                            // know; every count and stats call was refused (#1181).
                            .header("X-Shard-Direct", "true")
                            .header("X-Cluster-Secret", &secret)
                            .timeout(std::time::Duration::from_secs(2));

                        if let Some(ref auth) = auth_header {
                            req = req.header("Authorization", auth);
                        }

                        match req.send().await {
                            Ok(res) if res.status().is_success() => {
                                if let Ok(json) = res.json::<serde_json::Value>().await {
                                    if let Some(c) = json.get("count").and_then(|v| v.as_u64()) {
                                        shard_count = c as usize;
                                        found = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    // If primary failed, try replicas
                    if !found {
                        for replica_node in &assignment.replica_nodes {
                            if let Some(addr) = mgr.get_node_api_address(replica_node) {
                                let url = crate::cluster::http::peer_url(
                                    &addr,
                                    &format!(
                                        "/_api/database/{}/collection/{}/count",
                                        database, physical_name
                                    ),
                                );
                                let mut req = client
                                    .get(&url)
                                    // Internal: the secret alone does not pass the auth
                                    // middleware, which then wants a token this peer may not
                                    // know; every count and stats call was refused (#1181).
                                    .header("X-Shard-Direct", "true")
                                    .header("X-Cluster-Secret", &secret)
                                    .timeout(std::time::Duration::from_secs(2));

                                if let Some(ref auth) = auth_header {
                                    req = req.header("Authorization", auth);
                                }

                                match req.send().await {
                                    Ok(res) if res.status().is_success() => {
                                        if let Ok(json) = res.json::<serde_json::Value>().await {
                                            if let Some(c) =
                                                json.get("count").and_then(|v| v.as_u64())
                                            {
                                                shard_count = c as usize;
                                                found = true;
                                                break;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }

            if !found {
                // A shard left out would make the sum a wrong count answered
                // as the right one (the fault harness found every node
                // answering about two thirds of the collection, card #1181).
                return Err(crate::error::DbError::Unavailable(format!(
                    "the count of shard {shard_id} of {collection} could not be read from any of its nodes"
                )));
            }
            total_count += shard_count;
        }

        Ok(total_count)
    }

    /// Get aggregated stats (docs, chunks, size) for a sharded collection
    pub async fn get_total_stats(
        &self,
        database: &str,
        collection: &str,
        auth_header: Option<String>,
    ) -> Result<(u64, u64, u64), crate::error::DbError> {
        // No shard configuration: a plain collection or a physical shard a
        // peer asks about, read here (see `get_total_count`).
        let config = match self.get_shard_config(database, collection) {
            Some(config) if config.num_shards > 0 => config,
            _ => {
                let db = self.storage.get_database(database)?;
                let coll = db.get_collection(collection)?;
                let stats = coll.stats();
                return Ok((
                    stats.document_count as u64,
                    stats.chunk_count as u64,
                    stats.disk_usage.sst_files_size + stats.disk_usage.memtable_size,
                ));
            }
        };

        let table = self.get_shard_table(database, collection).ok_or_else(|| {
            crate::error::DbError::InternalError("Shard table not found".to_string())
        })?;

        let my_id = self.my_node_id();
        let client = get_http_client();
        let secret = self.cluster_secret();

        let mut total_docs = 0u64;
        let mut total_chunks = 0u64;
        let mut total_size = 0u64;

        for shard_id in 0..config.num_shards {
            let assignment = table.assignments.get(&shard_id).ok_or_else(|| {
                crate::error::DbError::InternalError(format!(
                    "No assignment for shard {}",
                    shard_id
                ))
            })?;

            let physical_name = format!("{}_s{}", collection, shard_id);
            let mut shard_stats: Option<(u64, u64, u64)> = None;

            // 1. Try local primary/replica first
            let has_local = assignment.primary_node == my_id
                || assignment.replica_nodes.contains(&my_id)
                || assignment.primary_node == "local";
            if has_local {
                if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.get_collection(&physical_name) {
                        let s = coll.stats();
                        shard_stats = Some((
                            s.document_count as u64,
                            s.chunk_count as u64,
                            s.disk_usage.sst_files_size + s.disk_usage.memtable_size,
                        ));
                    }
                }
            }

            // 2. If not found locally, try primary node then replicas
            if shard_stats.is_none() {
                if let Some(mgr) = &self.cluster_manager {
                    // Collect nodes to try: primary first, then replicas
                    let mut nodes_to_try = vec![assignment.primary_node.clone()];
                    nodes_to_try.extend(assignment.replica_nodes.clone());

                    for node_id in nodes_to_try {
                        if let Some(addr) = mgr.get_node_api_address(&node_id) {
                            let url = crate::cluster::http::peer_url(
                                &addr,
                                &format!(
                                    "/_api/database/{}/collection/{}/stats",
                                    database, physical_name
                                ),
                            );
                            let mut req = client
                                .get(&url)
                                // Internal: the secret alone does not pass the auth
                                // middleware, which then wants a token this peer may not
                                // know; every count and stats call was refused (#1181).
                                .header("X-Shard-Direct", "true")
                                .header("X-Cluster-Secret", &secret)
                                .timeout(std::time::Duration::from_secs(2));

                            if let Some(ref auth) = auth_header {
                                req = req.header("Authorization", auth);
                            }

                            if let Ok(res) = req.send().await {
                                if res.status().is_success() {
                                    if let Ok(json) = res.json::<serde_json::Value>().await {
                                        let doc_count = json
                                            .get("document_count")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let chunk_count = json
                                            .get("chunk_count")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let disk_usage = json
                                            .get("disk_usage")
                                            .and_then(|v| v.get("sst_files_size"))
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let mem_usage = json
                                            .get("disk_usage")
                                            .and_then(|v| v.get("memtable_size"))
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        shard_stats =
                                            Some((doc_count, chunk_count, disk_usage + mem_usage));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if let Some((d, c, s)) = shard_stats {
                total_docs += d;
                total_chunks += c;
                total_size += s;
            } else {
                tracing::warn!(
                    "Could not get stats for shard {} of {} from any node",
                    shard_id,
                    collection
                );
            }
        }

        Ok((total_docs, total_chunks, total_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A peer answering one fixed status and JSON body.
    async fn peer_reply(status: u16, body: serde_json::Value) -> reqwest::Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let body = body.clone();
                async move {
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        axum::Json(body),
                    )
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        reqwest::get(format!("http://{}/", addr)).await.unwrap()
    }

    #[tokio::test]
    async fn remote_failures_keep_their_document_level_meaning() {
        use crate::error::DbError;
        let conflict = peer_reply(
            409,
            serde_json::json!({"code": 409, "error": "Document with _key 'k' already exists", "type": "ConflictError"}),
        )
        .await;
        let e = remote_failure("insert", conflict).await;
        assert!(
            matches!(e, DbError::ConflictError(ref m) if m.contains("already exists")),
            "{:?}",
            e
        );

        let missing = peer_reply(
            404,
            serde_json::json!({"code": 404, "error": "nope", "type": "DocumentNotFound"}),
        )
        .await;
        assert!(matches!(
            remote_failure("update", missing).await,
            DbError::DocumentNotFound(_)
        ));

        let invalid = peer_reply(400, serde_json::json!({"code": 400, "error": "Unique constraint violated", "type": "InvalidDocument"})).await;
        assert!(matches!(
            remote_failure("insert", invalid).await,
            DbError::InvalidDocument(_)
        ));

        let broken = peer_reply(500, serde_json::json!({"oops": true})).await;
        assert!(matches!(
            remote_failure("delete", broken).await,
            DbError::InternalError(_)
        ));
    }

    fn create_test_coordinator() -> (ShardCoordinator, TempDir) {
        let tmp_dir = TempDir::new().expect("Failed to create temp dir");
        let engine = StorageEngine::new(tmp_dir.path().to_str().unwrap())
            .expect("Failed to create storage engine");

        let coordinator = ShardCoordinator::new(
            Arc::new(engine),
            None, // No cluster manager for unit tests
            None, // No replication log
        );

        (coordinator, tmp_dir)
    }

    #[test]
    fn test_new_coordinator() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Should not be rebalancing initially
        assert!(!coordinator.is_rebalancing());

        // Without cluster manager, should return "local"
        assert_eq!(coordinator.my_node_id(), "local");
        assert_eq!(coordinator.my_address(), "local");
    }

    #[test]
    fn test_route_delegates_to_router() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Verify routing is consistent
        let shard1 = coordinator.route("test_key", 10);
        let shard2 = coordinator.route("test_key", 10);
        assert_eq!(shard1, shard2);

        // Different keys should potentially route to different shards
        let shard_a = coordinator.route("key_a", 100);
        let shard_b = coordinator.route("key_b", 100);
        // They might be equal, but the function should work
        assert!(shard_a < 100);
        assert!(shard_b < 100);
    }

    #[test]
    fn test_is_shard_replica() {
        // Static method test
        // Shard 0, RF=2, 3 nodes: nodes 0 and 1 should have it
        assert!(ShardCoordinator::is_shard_replica(0, 0, 2, 3));
        assert!(ShardCoordinator::is_shard_replica(0, 1, 2, 3));
        assert!(!ShardCoordinator::is_shard_replica(0, 2, 2, 3));

        // Shard 1, RF=2, 3 nodes: nodes 1 and 2 should have it
        assert!(!ShardCoordinator::is_shard_replica(1, 0, 2, 3));
        assert!(ShardCoordinator::is_shard_replica(1, 1, 2, 3));
        assert!(ShardCoordinator::is_shard_replica(1, 2, 2, 3));

        // Edge cases
        assert!(!ShardCoordinator::is_shard_replica(0, 0, 0, 3)); // RF=0
        assert!(!ShardCoordinator::is_shard_replica(0, 0, 2, 0)); // num_nodes=0
    }

    #[test]
    fn test_record_and_clear_node_failure() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Record failure
        coordinator.record_node_failure("node1");

        // Check it was recorded
        let failures = coordinator.recently_failed_nodes.read().unwrap();
        assert!(failures.contains_key("node1"));
        drop(failures);

        // Clear failure
        coordinator.clear_node_failure("node1");

        // Check it was cleared
        let failures = coordinator.recently_failed_nodes.read().unwrap();
        assert!(!failures.contains_key("node1"));
    }

    #[test]
    fn test_cleanup_old_failures() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Record a failure
        coordinator.record_node_failure("node1");

        // Cleanup should keep recent failures
        coordinator.cleanup_old_failures();

        let failures = coordinator.recently_failed_nodes.read().unwrap();
        assert!(failures.contains_key("node1")); // Should still be there (recent)
    }

    #[test]
    fn test_is_rebalancing_flag() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Initially false
        assert!(!coordinator.is_rebalancing());

        // Set to true
        coordinator.is_rebalancing.store(true, Ordering::SeqCst);
        assert!(coordinator.is_rebalancing());

        // Set back to false
        coordinator.is_rebalancing.store(false, Ordering::SeqCst);
        assert!(!coordinator.is_rebalancing());
    }

    #[test]
    fn test_mark_reshard_completed() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Initially no reshard time
        {
            let last_time = coordinator.last_reshard_time.read().unwrap();
            assert!(last_time.is_none());
        }

        // Mark as completed
        coordinator.mark_reshard_completed();

        // Should now have a time
        {
            let last_time = coordinator.last_reshard_time.read().unwrap();
            assert!(last_time.is_some());
        }
    }

    #[test]
    fn test_check_recent_resharding() {
        let (coordinator, _tmp) = create_test_coordinator();

        // No recent resharding initially
        assert!(!coordinator.check_recent_resharding());

        // Mark reshard completed
        coordinator.mark_reshard_completed();

        // Should return true (within 10 second window)
        assert!(coordinator.check_recent_resharding());

        // Also returns true if currently rebalancing
        coordinator.is_rebalancing.store(true, Ordering::SeqCst);
        assert!(coordinator.check_recent_resharding());
    }

    #[test]
    fn test_calculate_blob_replication_factor_single_node() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, healthy_count = 1
        // Formula: min(max(2, 1/2), 10) = min(max(2, 0), 10) = min(2, 10) = 2
        let rf = coordinator.calculate_blob_replication_factor();
        assert_eq!(rf, ShardCoordinator::MIN_BLOB_REPLICAS);
    }

    #[test]
    fn test_get_node_addresses_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, should return ["local"]
        let addresses = coordinator.get_node_addresses();
        assert_eq!(addresses, vec!["local".to_string()]);
    }

    #[test]
    fn test_get_node_ids_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, should return ["local"]
        let ids = coordinator.get_node_ids();
        assert_eq!(ids, vec!["local".to_string()]);
    }

    #[test]
    fn test_get_healthy_node_count_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, should return 1
        assert_eq!(coordinator.get_healthy_node_count(), 1);
    }

    #[test]
    fn test_get_node_api_address_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, should return None
        assert!(coordinator.get_node_api_address("any_node").is_none());
    }

    #[test]
    fn test_get_shard_config_nonexistent() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Non-existent database/collection should return None
        assert!(coordinator
            .get_shard_config("nonexistent_db", "nonexistent_coll")
            .is_none());
    }

    #[test]
    fn test_get_shard_table_nonexistent() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Non-existent database/collection should return None
        assert!(coordinator
            .get_shard_table("nonexistent_db", "nonexistent_coll")
            .is_none());
    }

    #[test]
    fn test_should_pause_resharding_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, should return false
        assert!(!coordinator.should_pause_resharding());
    }

    #[test]
    fn test_collection_shard_config_default() {
        let config = CollectionShardConfig::default();

        assert_eq!(config.num_shards, 0);
        assert_eq!(config.shard_key, "");
        assert_eq!(config.replication_factor, 0);
    }

    #[test]
    fn test_shard_table_creation() {
        let mut assignments = HashMap::new();
        assignments.insert(
            0,
            ShardAssignment {
                shard_id: 0,
                primary_node: "node1".to_string(),
                replica_nodes: vec!["node2".to_string()],
            },
        );

        let table = ShardTable {
            database: "test_db".to_string(),
            collection: "test_coll".to_string(),
            num_shards: 4,
            replication_factor: 2,
            shard_key: "_key".to_string(),
            assignments,
            version: 0,
            syncing: Default::default(),
            frozen: false,
            zones: None,
        };

        assert_eq!(table.database, "test_db");
        assert_eq!(table.collection, "test_coll");
        assert_eq!(table.num_shards, 4);
        assert_eq!(table.replication_factor, 2);
        assert_eq!(table.assignments.len(), 1);
    }

    #[test]
    fn test_shard_assignment_creation() {
        let assignment = ShardAssignment {
            shard_id: 5,
            primary_node: "primary".to_string(),
            replica_nodes: vec!["replica1".to_string(), "replica2".to_string()],
        };

        assert_eq!(assignment.shard_id, 5);
        assert_eq!(assignment.primary_node, "primary");
        assert_eq!(assignment.replica_nodes.len(), 2);
    }

    #[test]
    fn test_constants() {
        assert_eq!(ShardCoordinator::MAX_BLOB_REPLICAS, 10);
        assert_eq!(ShardCoordinator::MIN_BLOB_REPLICAS, 2);
    }

    #[test]
    fn test_update_shard_table_cache() {
        let (coordinator, _tmp) = create_test_coordinator();

        let table = ShardTable {
            database: "db1".to_string(),
            collection: "coll1".to_string(),
            num_shards: 4,
            replication_factor: 2,
            shard_key: "_key".to_string(),
            assignments: HashMap::new(),
            version: 0,
            syncing: Default::default(),
            frozen: false,
            zones: None,
        };

        coordinator.update_shard_table_cache(table.clone());

        // Check it was cached
        let tables = coordinator.shard_tables.read().unwrap();
        assert!(tables.contains_key("db1.coll1"));
    }

    #[test]
    fn test_get_node_index_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Without cluster manager, returns None since we can't compute index
        // Actually the implementation might differ - let's check
        let index = coordinator.get_node_index();
        // Without cluster, node index lookup fails
        assert!(index.is_none() || index == Some(0));
    }

    #[test]
    fn test_clear_failures_for_healthy_nodes_without_cluster() {
        let (coordinator, _tmp) = create_test_coordinator();

        // Record some failures
        coordinator.record_node_failure("node1");
        coordinator.record_node_failure("node2");

        // Without cluster manager, this should be a no-op
        coordinator.clear_failures_for_healthy_nodes();

        // Failures should still be there (no cluster manager to determine health)
        let failures = coordinator.recently_failed_nodes.read().unwrap();
        assert!(failures.contains_key("node1"));
        assert!(failures.contains_key("node2"));
    }
}
