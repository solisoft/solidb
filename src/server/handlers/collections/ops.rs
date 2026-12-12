use super::super::system::{is_protected_collection, AppState};
use crate::{
    error::DbError,
    storage::{http_client::get_http_client, query_cache},
    sync::{LogEntry, Operation},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::Json,
};
use serde::Deserialize;
use serde_json::Value;

// ==================== Structs ====================

#[derive(Debug, Deserialize)]
pub struct PruneRequest {
    pub older_than: String,
}

// ==================== Handlers ====================

pub async fn truncate_collection(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, DbError> {
    // Protect system collections
    if is_protected_collection(&db_name, &coll_name) {
        return Err(DbError::BadRequest(format!(
            "Cannot truncate protected system collection: {}",
            coll_name
        )));
    }

    let database = state.storage.get_database(&db_name)?;
    // Emptying a collection is a write: same tiers as the document API.
    let collection = database.get_collection_for_write(
        &coll_name,
        crate::server::handlers::query::write_actor_from_claims(claims.as_deref()),
    )?;

    // Check if this is a direct shard truncate request (internal)
    let is_shard_direct = headers.contains_key("X-Shard-Direct")
        && claims
            .as_deref()
            .is_some_and(crate::server::auth::is_cluster_internal);
    let saved_shard_config = collection.get_shard_config();
    let mut total_count = 0usize;
    if let Some(config) = saved_shard_config.as_ref().filter(|c| c.num_shards > 0) {
        let coord = state
            .shard_coordinator
            .as_ref()
            .ok_or_else(|| DbError::Unavailable("Missing shard coordinator".into()))?;
        let table = coord
            .get_shard_table(&db_name, &coll_name)
            .filter(|t| !t.frozen && t.num_shards == config.num_shards)
            .ok_or_else(|| DbError::Unavailable("Missing or changing shard table".into()))?;
        // Resolve every assigned owner before starting the first deletion.
        // An unassigned node is not required to hold a copy.
        let local = coord.my_node_id();
        let mut here = Vec::new();
        let mut peers = Vec::new();
        for id in 0..config.num_shards {
            let name = format!("{coll_name}_s{id}");
            let a = table
                .assignments
                .get(&id)
                .ok_or_else(|| DbError::Unavailable(format!("Missing primary for {name}")))?;
            for node in std::iter::once(&a.primary_node).chain(&a.replica_nodes) {
                let primary = node == &a.primary_node;
                if node == &local || node == "local" {
                    here.push((database.get_collection(&name)?, primary));
                } else {
                    let addr = coord
                        .get_node_api_address(node)
                        .ok_or_else(|| DbError::Unavailable(format!("Missing owner {node}")))?;
                    let mut url = reqwest::Url::parse(&crate::cluster::http::peer_url(&addr, "/"))
                        .map_err(|e| DbError::InternalError(e.to_string()))?;
                    url.path_segments_mut()
                        .map_err(|_| DbError::InternalError("Invalid peer URL".into()))?
                        .extend([
                            "_api",
                            "database",
                            &db_name,
                            "collection",
                            &name,
                            "truncate",
                        ]);
                    peers.push((url, primary));
                }
            }
        }
        for (url, primary) in peers {
            let reply = get_http_client()
                .put(url)
                .header("X-Shard-Direct", "true")
                .header("X-Cluster-Secret", state.cluster_secret())
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| DbError::Unavailable(format!("Truncate may be partial: {e}")))?;
            #[derive(Deserialize)]
            struct Reply {
                deleted: usize,
            }
            let result = reply
                .json::<Reply>()
                .await
                .map_err(|e| DbError::Unavailable(format!("Unconfirmed truncate: {e}")))?;
            if primary {
                total_count += result.deleted;
            }
        }
        for (shard, primary) in here {
            let count = tokio::task::spawn_blocking(move || shard.truncate())
                .await
                .map_err(|e| DbError::InternalError(e.to_string()))??;
            if primary {
                total_count += count;
            }
        }
    }

    // Also truncate the logical collection (may have some data or metadata)
    let coll = collection.clone();
    let count = tokio::task::spawn_blocking(move || coll.truncate())
        .await
        .map_err(|e| DbError::InternalError(format!("Task error: {}", e)))??;
    total_count += count;

    // Restore shard config after truncating
    if let Some(config) = saved_shard_config.clone() {
        collection.set_shard_config(&config)?;
    }

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    // Record to replication log (only for non-direct requests to avoid duplicate logging)
    if !is_shard_direct {
        if let Some(ref log) = state.replication_log {
            let entry = LogEntry {
                sequence: 0,
                node_id: "".to_string(),
                database: db_name.clone(),
                collection: coll_name.clone(),
                operation: Operation::TruncateCollection,
                key: "".to_string(),
                data: None,
                timestamp: chrono::Utc::now().timestamp_millis() as u64,
                origin_sequence: None,
            };
            let _ = log.append(entry);
        }
    }

    Ok(Json(serde_json::json!({
        "database": db_name,
        "collection": coll_name,
        "deleted": total_count,
        "status": "truncated"
    })))
}

pub async fn compact_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<Json<Value>, DbError> {
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;
    collection.compact();

    Ok(Json(serde_json::json!({
        "database": db_name,
        "collection": coll_name,
        "status": "compacted"
    })))
}

/// Repair sharded collection by removing misplaced documents
pub async fn repair_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<Json<Value>, DbError> {
    if let Some(coordinator) = &state.shard_coordinator {
        let report = coordinator
            .repair_collection(&db_name, &coll_name)
            .await
            .map_err(DbError::InternalError)?;

        Ok(Json(serde_json::json!({
            "status": "repaired",
            "report": report
        })))
    } else {
        Err(DbError::BadRequest(
            crate::server::handlers::cluster::NOT_A_CLUSTER.to_string(),
        ))
    }
}

pub async fn prune_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Json(payload): Json<PruneRequest>,
) -> Result<Json<Value>, DbError> {
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    // Parse timestamp
    let dt = chrono::DateTime::parse_from_rfc3339(&payload.older_than).map_err(|_| {
        DbError::BadRequest("Invalid timestamp format (ISO8601 required)".to_string())
    })?;

    let timestamp_ms = dt.timestamp_millis();
    if timestamp_ms < 0 {
        return Err(DbError::BadRequest(
            "Timestamp cannot be negative".to_string(),
        ));
    }

    let count = collection.prune_older_than(timestamp_ms as u64)?;

    Ok(Json(serde_json::json!({ "deleted": count })))
}
