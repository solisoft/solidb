use super::system::{get_dir_size, AppState};

/// What a cluster-only endpoint answers on a node started without a
/// cluster: the caller's mistake (400), not the server's (it was a 500
/// until card #1184's malformed-input sweep).
pub const NOT_A_CLUSTER: &str = "this node is not in cluster mode";
use crate::server::auth::Claims;
use crate::server::authorization::PermissionAction;
use crate::{error::DbError, sync::NodeStats};
use axum::{
    extract::{Json, State},
    http::HeaderMap,
    Extension,
};
use serde::{Deserialize, Serialize};

async fn require_cluster_admin(claims: &Claims, state: &AppState) -> Result<(), DbError> {
    crate::server::authz_middleware::enforce(claims, state, PermissionAction::Admin, None).await
}

// ==================== Sync Log Admin ====================

#[derive(Debug, Serialize)]
pub struct SyncLogStatsResponse {
    pub disabled: bool,
    pub current_sequence: u64,
    pub oldest_sequence: Option<u64>,
    pub entry_count: u64,
}

/// Returns size and watermarks for the local sync log.
///
/// Useful before deciding what `before_sequence` to pass to the prune
/// endpoint. `entry_count` walks the keyspace and is therefore O(N).
pub async fn sync_log_stats(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<SyncLogStatsResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let log = state
        .replication_log
        .as_ref()
        .ok_or_else(|| DbError::InternalError("Replication log not available".to_string()))?;

    Ok(Json(SyncLogStatsResponse {
        disabled: log.is_disabled(),
        current_sequence: log.current_sequence(),
        oldest_sequence: log.oldest_sequence(),
        entry_count: log.entry_count(),
    }))
}

#[derive(Debug, Deserialize)]
pub struct SyncLogPruneRequest {
    /// Delete every entry with `sequence < before_sequence`.
    pub before_sequence: u64,
}

#[derive(Debug, Serialize)]
pub struct SyncLogPruneResponse {
    pub removed: u64,
    pub current_sequence: u64,
    pub oldest_sequence: Option<u64>,
}

/// Manually prune the sync log up to the given sequence.
///
/// Caller is responsible for ensuring no peer still needs entries with
/// `sequence < before_sequence`. Use `GET /_api/cluster/sync-log/stats`
/// to see the current head; a safe-by-default prune is also performed
/// periodically by the SyncWorker when peer high-watermarks are known.
pub async fn sync_log_prune(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<SyncLogPruneRequest>,
) -> Result<Json<SyncLogPruneResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let log = state
        .replication_log
        .as_ref()
        .ok_or_else(|| DbError::InternalError("Replication log not available".to_string()))?;

    let removed = log
        .prune_before(req.before_sequence)
        .map_err(|e| DbError::InternalError(format!("prune failed: {}", e)))?;

    Ok(Json(SyncLogPruneResponse {
        removed,
        current_sequence: log.current_sequence(),
        oldest_sequence: log.oldest_sequence(),
    }))
}

// ==================== Cluster Info ====================

#[derive(Debug, Serialize)]
pub struct ClusterInfoResponse {
    pub node_id: String,
    pub is_cluster_mode: bool,
    pub cluster_config: Option<ClusterConfigInfo>,
    // System Stats
    pub cpu_usage: f32,
    pub memory_usage: u64,
    pub memory_total: u64,
    pub uptime: u64,
    pub os_name: String,
    pub os_version: String,
    pub hostname: String,
    pub num_cpus: usize,
}

#[derive(Debug, Serialize)]
pub struct ClusterConfigInfo {
    pub node_id: String,
    pub peers: Vec<String>,
    pub replication_port: u16,
}

pub async fn cluster_info(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<ClusterInfoResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let node_id = state.storage.node_id().to_string();
    let is_cluster_mode = state.storage.is_cluster_mode();

    let cluster_config = state.storage.cluster_config().map(|c| ClusterConfigInfo {
        node_id: c.node_id.clone(),
        peers: c.peers.clone(),
        replication_port: c.replication_port,
    });

    // Collect System Stats
    let (cpu_usage, memory_usage, memory_total, uptime, os_name, os_version, hostname, num_cpus) = {
        let mut sys = state.system_monitor.lock().unwrap();

        // Refresh specific stats
        sys.refresh_cpu_all();
        sys.refresh_memory();

        let cpu = sys.global_cpu_usage();
        let mem_used = sys.used_memory();
        let mem_total = sys.total_memory();
        let up = sysinfo::System::uptime();
        let name = sysinfo::System::name().unwrap_or_else(|| "Unknown".to_string());
        let version = sysinfo::System::kernel_version().unwrap_or_else(|| "Unknown".to_string());
        let host = sysinfo::System::host_name().unwrap_or_else(|| "Unknown".to_string());
        let cores = sys.cpus().len();

        (cpu, mem_used, mem_total, up, name, version, host, cores)
    };

    Ok(Json(ClusterInfoResponse {
        node_id,
        is_cluster_mode,
        cluster_config,
        cpu_usage,
        memory_usage,
        memory_total,
        uptime,
        os_name,
        os_version,
        hostname,
        num_cpus,
    }))
}

// ==================== Cluster Status ====================

/// Extended stats for the monitoring dashboard
#[derive(Debug, Serialize)]
pub struct MonitoringStats {
    // Core stats (same data as NodeStats, but with dashboard-expected field names)
    pub cpu_usage_percent: f32,
    pub memory_used_mb: u64,
    pub memory_total_mb: u64,
    pub storage_bytes: u64,
    pub request_count: u64,
    pub query_count: u64,
    pub write_count: u64,
    pub database_count: usize,
    pub collection_count: usize,
    pub document_count: u64,
    pub uptime_secs: u64,
    // Storage details
    pub total_sst_size: u64,
    pub total_memtable_size: u64,
    pub total_live_size: u64,
    pub total_file_count: u64,
    pub total_chunk_count: u64,
    // System
    pub system_load_avg: f64,
}

#[derive(Debug, Serialize)]
pub struct ClusterStatusResponse {
    pub node_id: String,
    pub status: String,
    pub replication_port: u16,
    pub current_sequence: u64,
    pub log_entries: usize,
    pub peers: Vec<PeerStatusResponse>,
    pub data_dir: String,
    pub stats: MonitoringStats,
}

#[derive(Debug, Serialize)]
pub struct PeerStatusResponse {
    pub address: String,
    pub is_connected: bool,
    pub last_seen_secs_ago: u64,
    pub replication_lag: u64,
    pub stats: Option<NodeStats>,
}

/// Sysinfo data extracted under a short lock, passed to generate_cluster_status.
pub use crate::cluster::stats::{collect_sysinfo, SysInfo};

/// Generate cluster status data (shared between HTTP and WebSocket handlers).
/// Takes pre-extracted sysinfo to avoid holding the mutex during heavy I/O.
pub fn generate_cluster_status(state: &AppState, sysinfo: &SysInfo) -> ClusterStatusResponse {
    let node_id = state.storage.node_id().to_string();
    let data_dir = state.storage.data_dir().to_string();

    let replication_port = if let Some(ref manager) = state.cluster_manager {
        let addr = manager.get_local_address();
        addr.split(':')
            .next_back()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(6746)
    } else {
        state
            .storage
            .cluster_config()
            .map(|c| c.replication_port)
            .unwrap_or(6746)
    };

    // Calculate stats
    let databases = state.storage.list_databases();
    let database_count = databases.len();

    let mut collection_count = 0;
    let mut document_count: u64 = 0;
    let mut total_file_count: u64 = 0;
    let mut total_chunk_count: u64 = 0;
    let mut total_sst_size: u64 = 0;
    let mut total_memtable_size: u64 = 0;
    let mut total_live_size: u64 = 0;

    // Grouped in one pass: per-database listing rescans the whole column-family
    // list for each database, which is O(dbs x cfs) on an endpoint the admin UI
    // polls.
    let grouped = state.storage.collections_grouped();
    for db_name in &databases {
        if let Ok(db) = state.storage.get_database(db_name) {
            let Some(coll_names) = grouped.get(db_name) else {
                continue;
            };
            collection_count += coll_names.len();
            for coll_name in coll_names {
                if let Ok(coll) = db.system_collection(coll_name) {
                    let coll_stats = coll.stats();
                    document_count += coll_stats.document_count as u64;
                    total_file_count += coll_stats.disk_usage.num_sst_files;
                    total_chunk_count += coll_stats.chunk_count as u64;
                    total_sst_size += coll_stats.disk_usage.sst_files_size;
                    total_memtable_size += coll_stats.disk_usage.memtable_size;
                    total_live_size += coll_stats.disk_usage.live_data_size;
                }
            }
        }
    }

    // Storage size (approximate from data directory, fallback to RocksDB stats)
    let storage_bytes = match get_dir_size(&data_dir) {
        Ok(size) if size > 0 => size,
        _ => total_sst_size + total_memtable_size + total_live_size,
    };

    // Uptime
    let uptime_secs = state.startup_time.elapsed().as_secs();

    // Counters
    let request_count = state
        .request_counter
        .load(std::sync::atomic::Ordering::Relaxed);
    let query_count = state
        .query_counter
        .load(std::sync::atomic::Ordering::Relaxed);
    let write_count = state
        .write_counter
        .load(std::sync::atomic::Ordering::Relaxed);

    // System Load
    let system_load_avg = sysinfo::System::load_average().one;

    let stats = MonitoringStats {
        cpu_usage_percent: sysinfo.cpu_usage_percent,
        memory_used_mb: sysinfo.memory_used_bytes / (1024 * 1024),
        memory_total_mb: sysinfo.memory_total_mb,
        storage_bytes,
        request_count,
        query_count,
        write_count,
        database_count,
        collection_count,
        document_count,
        uptime_secs,
        total_sst_size,
        total_memtable_size,
        total_live_size,
        total_file_count,
        total_chunk_count,
        system_load_avg,
    };

    // Get live status from cluster manager and replication log
    if let Some(ref manager) = state.cluster_manager {
        let member_list = manager.state().get_all_members();

        let status = if member_list.iter().any(|m| {
            m.status == crate::cluster::state::NodeStatus::Active
                && m.node.id != manager.local_node_id()
        }) {
            "cluster".to_string()
        } else if member_list.len() > 1 {
            "cluster-connecting".to_string()
        } else {
            "cluster-ready".to_string()
        };

        let (current_seq, count) = if let Some(log) = &state.replication_log {
            {
                // Retained entries: sequences are contiguous from the oldest
                // unpruned one. Counting keys would walk the whole log on
                // every poll of this endpoint.
                let current = log.current_sequence();
                let retained = log
                    .oldest_sequence()
                    .map_or(0, |oldest| current.saturating_sub(oldest) + 1);
                (current, retained)
            }
        } else {
            (0, 0)
        };

        let peers: Vec<PeerStatusResponse> = member_list
            .into_iter()
            .filter(|m| m.node.id != manager.local_node_id())
            .map(|m| {
                let replication_lag = current_seq.saturating_sub(m.last_sequence);
                PeerStatusResponse {
                    address: m.node.address,
                    is_connected: m.status == crate::cluster::state::NodeStatus::Active,
                    last_seen_secs_ago: (chrono::Utc::now().timestamp_millis() as u64
                        - m.last_heartbeat)
                        / 1000,
                    replication_lag,
                    stats: None,
                }
            })
            .collect();

        ClusterStatusResponse {
            node_id: manager.local_node_id(),
            status,
            replication_port,
            current_sequence: current_seq,
            log_entries: count as usize,
            peers,
            data_dir,
            stats,
        }
    } else {
        ClusterStatusResponse {
            node_id,
            status: "standalone".to_string(),
            replication_port,
            current_sequence: 0,
            log_entries: 0,
            peers: vec![],
            data_dir,
            stats,
        }
    }
}

pub async fn cluster_status(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<ClusterStatusResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let sysinfo = {
        let mut sys = state.system_monitor.lock().unwrap();
        collect_sysinfo(&mut sys)
    };
    Ok(Json(generate_cluster_status(&state, &sysinfo)))
}

// ==================== Cluster Remove Node ====================

#[derive(Debug, Deserialize)]
pub struct RemoveNodeRequest {
    /// The address of the node to remove (e.g., "localhost:6775")
    pub node_address: String,
}

#[derive(Debug, Serialize)]
pub struct RemoveNodeResponse {
    pub success: bool,
    pub message: String,
    pub removed_node: String,
    pub remaining_nodes: Vec<String>,
}

/// Remove a node from the cluster and trigger rebalancing
pub async fn cluster_remove_node(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<RemoveNodeRequest>,
) -> Result<Json<RemoveNodeResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let node_addr = req.node_address;

    // Get the shard coordinator
    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    // The placement authority (the writer node) moves the node's shards to
    // the others before it drops them from the placement (card #1094);
    // another node passes the request on.
    if state.cluster_manager.is_some() && !coordinator.is_placement_authority() {
        let address = coordinator.placement_authority_address().ok_or_else(|| {
            DbError::Unavailable(
                "no writer node is elected to decide shard placement; try again".to_string(),
            )
        })?;
        let r = crate::storage::http_client::get_http_client()
            .post(crate::cluster::http::peer_url(
                &address,
                "/_api/cluster/remove-node",
            ))
            .header("X-Shard-Direct", "true")
            .header("X-Cluster-Secret", state.cluster_secret())
            .timeout(crate::cluster::http::stream_timeout())
            .json(&serde_json::json!({"node_address": node_addr}))
            .send()
            .await
            .map_err(|e| DbError::Unavailable(e.to_string()))?;
        if let Some(manager) = state.cluster_manager.as_ref() {
            manager.forget_node(&node_addr);
        }
        let status = r.status();
        let body: serde_json::Value = r.json().await.unwrap_or_default();
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Err(DbError::Unavailable(format!(
                "the writer node cannot remove the node yet; try again ({body})"
            )));
        }
        if !status.is_success() {
            return Err(DbError::InternalError(format!(
                "remove-node on the writer node: HTTP {status} {body}"
            )));
        }
        return Ok(Json(RemoveNodeResponse {
            success: true,
            message: body["message"].as_str().unwrap_or_default().to_string(),
            removed_node: body["removed_node"]
                .as_str()
                .unwrap_or(&node_addr)
                .to_string(),
            remaining_nodes: body["remaining_nodes"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        }));
    }
    let removed = if state.cluster_manager.is_some() {
        coordinator.decommission(&node_addr).await?
    } else {
        coordinator.remove_node(&node_addr).await?;
        node_addr.clone()
    };
    // Removed on purpose: it no longer counts in the writer's majority.
    if let Some(manager) = state.cluster_manager.as_ref() {
        manager.forget_node(&node_addr);
        manager.forget_node(&removed);
    }
    let remaining: Vec<String> = state
        .cluster_manager
        .as_ref()
        .map(|m| {
            let mut ids: Vec<String> = m
                .known_nodes()
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| *id != removed)
                .collect();
            ids.push(m.local_node_id());
            ids.sort();
            ids
        })
        .unwrap_or_else(|| coordinator.get_node_addresses());

    Ok(Json(RemoveNodeResponse {
        success: true,
        message: format!("Node {} removed: its shards moved to the others", removed),
        removed_node: removed,
        remaining_nodes: remaining,
    }))
}

// ==================== Cluster Rebalance ====================

#[derive(Debug, Serialize)]
pub struct RebalanceResponse {
    pub success: bool,
    pub message: String,
}

/// Trigger cluster rebalancing
pub async fn cluster_rebalance(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<RebalanceResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    coordinator.rebalance().await?;

    Ok(Json(RebalanceResponse {
        success: true,
        message: "Rebalancing complete".to_string(),
    }))
}

/// Trigger cleanup of orphaned shard collections on this node
/// Called by cluster broadcast after resharding contraction
pub async fn cluster_cleanup(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Vec<crate::sharding::coordinator::ShardTable>>>,
) -> Result<Json<serde_json::Value>, DbError> {
    // Verify cluster secret
    let secret = state.cluster_secret();
    let request_secret = headers
        .get("X-Cluster-Secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if secret.is_empty() {
        return Err(DbError::InternalError(
            "Cluster keyfile not configured".to_string(),
        ));
    }
    if !crate::server::auth::constant_time_eq(request_secret.as_bytes(), secret.as_bytes()) {
        return Err(DbError::BadRequest("Invalid cluster secret".to_string()));
    }

    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    // Update shard tables if provided
    if let Some(Json(tables)) = body {
        tracing::info!(
            "CLEANUP: Received {} updated shard tables from coordinator",
            tables.len()
        );
        for table in tables {
            coordinator.update_shard_table_cache(table);
        }
    }

    let cleaned = coordinator.cleanup_orphaned_shards().await?;

    Ok(Json(serde_json::json!({
        "success": true,
        "cleaned": cleaned
    })))
}

/// Handle reshard request for removed shards during contraction
/// Called by the coordinating node to have this node migrate data from a removed shard
#[derive(Debug, Deserialize)]
pub struct ReshardRequest {
    database: String,
    collection: String,
    old_shards: u16,
    new_shards: u16,
    removed_shard_id: u16,
}

pub async fn cluster_reshard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ReshardRequest>,
) -> Result<Json<serde_json::Value>, DbError> {
    // Verify cluster secret
    let secret = state.cluster_secret();
    let request_secret = headers
        .get("X-Cluster-Secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if secret.is_empty() {
        return Err(DbError::InternalError(
            "Cluster keyfile not configured".to_string(),
        ));
    }
    if !crate::server::auth::constant_time_eq(request_secret.as_bytes(), secret.as_bytes()) {
        return Err(DbError::BadRequest("Invalid cluster secret".to_string()));
    }

    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    tracing::info!(
        "RESHARD: Processing migration request for removed shard {}_s{} ({} -> {} shards)",
        request.collection,
        request.removed_shard_id,
        request.old_shards,
        request.new_shards
    );

    // Migrate documents from the removed shard to their new locations
    let physical_name = format!("{}_s{}", request.collection, request.removed_shard_id);

    let db = state.storage.get_database(&request.database)?;
    let physical_coll = match db.get_collection(&physical_name) {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(
                "RESHARD: Physical shard {} not found locally",
                physical_name
            );
            return Ok(Json(serde_json::json!({
                "success": true,
                "message": "Shard not found locally",
                "migrated": 0
            })));
        }
    };

    let main_coll = db.get_collection(&request.collection)?;
    let config = main_coll
        .get_shard_config()
        .ok_or_else(|| DbError::InternalError("Missing shard config".to_string()))?;

    // Audit P8: page through the removed shard instead of loading it whole
    // (and then copying it into a move list). Each page is upserted to its
    // new shard and deleted from this one before the next page is read; the
    // cursor is a key, so the deletes do not disturb the scan.
    tracing::info!(
        "RESHARD: Migrating {} documents from removed shard {}",
        physical_coll.count(),
        physical_name
    );

    const PAGE_SIZE: usize = 1000;
    let mut migrated = 0;
    let mut candidates = 0usize;
    let mut cursor = crate::sharding::scan::ScanCursor::start();

    loop {
        let (documents, next_cursor) =
            crate::sharding::scan::scan_page_blocking(physical_coll.clone(), cursor, PAGE_SIZE)
                .await
                .map_err(DbError::InternalError)?;

        let docs_to_move: Vec<(String, serde_json::Value)> = documents
            .into_iter()
            .filter(|doc| {
                // Only move if going to a different shard (which it should,
                // since this shard is being removed)
                crate::sharding::router::ShardRouter::route(&doc.key, request.new_shards)
                    != request.removed_shard_id
            })
            .map(|doc| {
                let value = doc.to_value();
                (doc.key, value)
            })
            .collect();

        if !docs_to_move.is_empty() {
            let batch_len = docs_to_move.len();
            candidates += batch_len;
            // Use upsert via coordinator
            match coordinator
                .upsert_batch_to_shards(
                    &request.database,
                    &request.collection,
                    &config,
                    docs_to_move,
                )
                .await
            {
                Ok(successful_keys) => {
                    if !successful_keys.is_empty() {
                        // Moved: remove from the source so it is not duplicated.
                        let _ = physical_coll.delete_batch(successful_keys.clone());
                        migrated += successful_keys.len();
                    }

                    if successful_keys.len() < batch_len {
                        tracing::warn!(
                            "RESHARD: Batch partial success ({}/{}) - kept failed docs in source",
                            successful_keys.len(),
                            batch_len
                        );
                    }
                }
                Err(e) => {
                    tracing::error!("RESHARD: Batch migration failed: {}", e);
                }
            }
        }

        match next_cursor {
            Some(c) => cursor = c,
            None => break,
        }
    }

    if candidates == 0 {
        return Ok(Json(serde_json::json!({
            "success": true,
            "message": "No documents to migrate",
            "migrated": 0
        })));
    }

    tracing::info!(
        "RESHARD: Migrated {} documents from removed shard {}",
        migrated,
        physical_name
    );

    Ok(Json(serde_json::json!({
        "success": true,
        "migrated": migrated
    })))
}

// ==================== Blob Distribution & Rebalancing ====================

#[derive(Debug, Serialize)]
pub struct BlobDistributionResponse {
    pub nodes: Vec<BlobNodeStats>,
    pub total_chunks: usize,
    pub total_bytes: u64,
    pub mean_chunks_per_node: f64,
    pub std_dev: f64,
    pub imbalance_ratio: f64,
    pub needs_rebalancing: bool,
    pub config: BlobRebalanceConfigInfo,
}

#[derive(Debug, Serialize)]
pub struct BlobNodeStats {
    pub node_id: String,
    pub chunk_count: usize,
    pub total_bytes: u64,
    pub collections: Vec<BlobCollectionStats>,
}

#[derive(Debug, Serialize)]
pub struct BlobCollectionStats {
    pub collection: String,
    pub chunk_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct BlobRebalanceConfigInfo {
    pub interval_secs: u64,
    pub imbalance_threshold: f64,
    pub min_chunks_to_rebalance: usize,
    pub batch_size: usize,
    pub enabled: bool,
}

pub async fn local_blob_stats(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<crate::sharding::blob_rebalance::NodeBlobStats>, DbError> {
    state.require_cluster_secret(&headers)?;
    let worker = state
        .blob_rebalance_worker
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.into()))?;
    worker
        .get_local_blob_stats()
        .await
        .map(Json)
        .map_err(DbError::InternalError)
}

pub async fn blob_distribution(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<BlobDistributionResponse>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let worker = state
        .blob_rebalance_worker
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    let config = worker.config();
    let all_stats = worker
        .collect_node_stats()
        .await
        .map_err(|e| DbError::InternalError(format!("Failed to collect blob stats: {}", e)))?;

    let metrics = worker
        .calculate_distribution_metrics(&all_stats)
        .map_err(|e| DbError::InternalError(format!("Failed to calculate metrics: {}", e)))?;

    let total_chunks: usize = all_stats.iter().map(|n| n.chunk_count).sum();
    let total_bytes: u64 = all_stats.iter().map(|n| n.total_bytes).sum();

    let imbalance_ratio = if metrics.mean_chunks > 0.0 {
        metrics.std_dev / metrics.mean_chunks
    } else {
        0.0
    };

    let needs_rebalancing = total_chunks >= config.min_chunks_to_rebalance
        && imbalance_ratio >= config.imbalance_threshold;

    let nodes: Vec<BlobNodeStats> = all_stats
        .into_iter()
        .map(|n| {
            let collections: Vec<BlobCollectionStats> = n
                .collections
                .iter()
                .map(|(name, stats)| BlobCollectionStats {
                    collection: name.clone(),
                    chunk_count: stats.chunk_count,
                    total_bytes: stats.total_bytes,
                })
                .collect();

            BlobNodeStats {
                node_id: n.node_id,
                chunk_count: n.chunk_count,
                total_bytes: n.total_bytes,
                collections,
            }
        })
        .collect();

    Ok(Json(BlobDistributionResponse {
        nodes,
        total_chunks,
        total_bytes,
        mean_chunks_per_node: metrics.mean_chunks,
        std_dev: metrics.std_dev,
        imbalance_ratio,
        needs_rebalancing,
        config: BlobRebalanceConfigInfo {
            interval_secs: config.interval_secs,
            imbalance_threshold: config.imbalance_threshold,
            min_chunks_to_rebalance: config.min_chunks_to_rebalance,
            batch_size: config.batch_size,
            enabled: config.enabled,
        },
    }))
}

#[derive(Debug, Deserialize)]
pub struct BlobRebalanceRequest {
    #[serde(default = "default_force")]
    pub force: bool,
}

fn default_force() -> bool {
    false
}

pub async fn blob_rebalance(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<BlobRebalanceRequest>,
) -> Result<Json<serde_json::Value>, DbError> {
    require_cluster_admin(&claims, &state).await?;
    let worker = state
        .blob_rebalance_worker
        .as_ref()
        .ok_or_else(|| DbError::BadRequest(NOT_A_CLUSTER.to_string()))?;

    if request.force {
        worker
            .check_and_rebalance()
            .await
            .map_err(|e| DbError::InternalError(format!("Blob rebalance failed: {}", e)))?;
        Ok(Json(serde_json::json!({
            "success": true,
            "message": "Blob rebalancing triggered successfully"
        })))
    } else {
        let all_stats = worker
            .collect_node_stats()
            .await
            .map_err(|e| DbError::InternalError(format!("Failed to collect blob stats: {}", e)))?;

        let metrics = worker
            .calculate_distribution_metrics(&all_stats)
            .map_err(|e| DbError::InternalError(format!("Failed to calculate metrics: {}", e)))?;

        let total_chunks: usize = all_stats.iter().map(|n| n.chunk_count).sum();
        let config = worker.config();

        let imbalance_ratio = if metrics.mean_chunks > 0.0 {
            metrics.std_dev / metrics.mean_chunks
        } else {
            0.0
        };

        let needs_rebalancing = total_chunks >= config.min_chunks_to_rebalance
            && imbalance_ratio >= config.imbalance_threshold;

        Ok(Json(serde_json::json!({
            "success": true,
            "message": if needs_rebalancing {
                "Rebalancing recommended"
            } else {
                "No rebalancing needed"
            },
            "needs_rebalancing": needs_rebalancing,
            "total_chunks": total_chunks,
            "mean_chunks_per_node": metrics.mean_chunks,
            "std_dev": metrics.std_dev,
            "imbalance_ratio": imbalance_ratio,
            "threshold": config.imbalance_threshold,
            "min_chunks_required": config.min_chunks_to_rebalance
        })))
    }
}

// ==================== Shard placement between nodes (cards #1092–#1094) ====================

/// `POST /_api/cluster/shard-tables`, between nodes only: the placement
/// authority's tables; each is taken if newer than this node's.
pub async fn shard_tables(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(tables): Json<Vec<crate::sharding::ShardTable>>,
) -> Result<Json<serde_json::Value>, DbError> {
    if claims.sub != crate::server::auth::CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster sends shard tables".to_string(),
        ));
    }
    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest("no shard coordinator here".to_string()))?;
    let adopted = tables
        .into_iter()
        .filter(|t| coordinator.adopt_table(t.clone()))
        .count();
    Ok(Json(serde_json::json!({"adopted": adopted})))
}

/// `GET /_api/cluster/shard-tables`, between nodes only: this node's
/// tables, for a placement authority that may have missed newer ones.
pub async fn shard_tables_list(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Vec<crate::sharding::ShardTable>>, DbError> {
    if claims.sub != crate::server::auth::CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster reads shard tables".to_string(),
        ));
    }
    Ok(Json(
        state
            .shard_coordinator
            .as_ref()
            .map(|c| c.all_tables())
            .unwrap_or_default(),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ShardCopyRequest {
    pub database: String,
    pub collection: String,
    pub shard: u16,
    pub source: String,
}

/// `POST /_api/cluster/shard-copy`, between nodes only: fill this node's
/// copy of a shard from `source` before it counts as a holder.
pub async fn shard_copy(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<ShardCopyRequest>,
) -> Result<Json<serde_json::Value>, DbError> {
    if claims.sub != crate::server::auth::CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster asks for a shard copy".to_string(),
        ));
    }
    let coordinator = state
        .shard_coordinator
        .as_ref()
        .ok_or_else(|| DbError::BadRequest("no shard coordinator here".to_string()))?;
    let copied = coordinator
        .copy_shard_in(&req.database, &req.collection, req.shard, &req.source)
        .await?;
    Ok(Json(serde_json::json!({"copied": copied})))
}
